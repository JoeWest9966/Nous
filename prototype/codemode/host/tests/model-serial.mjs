// #161 阶段 4（p4b）：`models.*` 付费调用的宿主侧**真串行**（票 §4.9）。
// 阶段 3 只给第 5 个在飞调用打 `waiting` 标记，串行执行甩给启动方；阶段 4 改成宿主真的排队：
//   - `calls` 里最多 4 个（上游上限）内部模型调用，**按 call id 升序**（脚本的调用顺序）；
//   - 其余仍在脚本里等结果的模型调用进 `queuedCalls`：**没有 nested 任务身份**（驱动方
//     不该拿它建任务）、没有副作用、也不许被 settle（settle 排队中的 id 是 no-op + 审计）；
//   - 一个槽空出来后，下一次 `advance` 按顺序放出下一个（FIFO），不是一次全放；
//   - 脚本结束时还没排到/没结算的调用在结果 details 里是 `cancelled`，绝不"起一个空任务"。
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { HostClient } from "./driver.mjs";

const MODELS = {
  chat: [{ provider: "p", id: "c1" }],
  classifier: [{ provider: "p", id: "clf" }],
  image: [{ provider: "p", id: "img" }],
  available: {
    chat: [{ provider: "p", id: "c1" }],
    classifier: [{ provider: "p", id: "clf" }],
    image: [{ provider: "p", id: "img" }],
  },
};

const CLASSIFY_CONTEXT = {
  state: { text: "hello" },
  questions: { q: { type: "bool", instructions: "is it positive?", criteria: { true: "yes", false: "no" } } },
};

const FIVE = `
  const context = ${JSON.stringify(CLASSIFY_CONTEXT)};
  return await Promise.all([1, 2, 3, 4, 5].map(() => models.classify({ provider: "p", id: "clf" }, context)));
`;

function classifyAnswer(value) {
  return { ok: true, value: { answers: { q: value }, stopReason: "stop" } };
}

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  await client.hello();

  // 1. 一次 5 个：4 个进 calls（升序），第 5 个进 queuedCalls（没有任务身份）
  {
    let state = await client.send({ type: "begin", run: "r-mser-queue", models: MODELS, code: FIVE });
    assert.equal(state.state, "idle", JSON.stringify(state));
    assert.equal(state.calls.length, 4, "最多 4 个在飞（上游同数）");
    assert.deepEqual(state.calls.map((call) => call.target), ["internal", "internal", "internal", "internal"]);
    assert.deepEqual(
      state.calls.map((call) => call.id),
      [...state.calls.map((call) => call.id)].sort((a, b) => a - b),
      "在飞调用按 call id 升序（脚本调用顺序）",
    );
    assert.equal(state.calls.every((call) => call.waiting === undefined), true, "不是靠 waiting 标记");
    assert.equal(state.queuedCalls.length, 1, "第 5 个真排队，不只打标记");
    const queued = state.queuedCalls[0];
    assert.equal(queued.queued, true);
    assert.equal(queued.fn, "tools.pi.codemode.models.classify");
    assert.ok(queued.id > state.calls[3].id, "排队的是后到的那一个");
    assert.deepEqual(queued.args[0].model, { provider: "p", id: "clf" });

    // 2. settle 排队中的 id：no-op（不执行、不产生结果），审计留痕
    const bogus = await client.send({
      type: "settle", run: "r-mser-queue", callId: queued.id, ok: true,
      value: { answers: { q: false }, stopReason: "stop" },
    });
    assert.equal(bogus.settled, false, "排队中的调用不许被结算");
    assert.equal(bogus.queued, true);
    const audit = readFileSync(auditFile, "utf8").trim().split("\n").map((line) => JSON.parse(line));
    assert.ok(
      audit.some((event) => event.event === "settle_unknown" && event.reason === "queued" && event.callId === queued.id),
      "排队调用的越权 settle 要留痕（判据不许空跑）",
    );

    // 3. 槽空出来 → 下一次 advance 按 FIFO 放出下一个（不是全放）
    const first = state.calls[0];
    await client.send({ type: "settle", run: "r-mser-queue", callId: first.id, ...classifyAnswer(1) });
    state = await client.send({ type: "advance", run: "r-mser-queue" });
    assert.equal(state.state, "idle");
    assert.equal(state.calls.length, 4, "空一个槽只补一个");
    assert.equal(state.queuedCalls.length, 0);
    assert.equal(state.calls[3].id, queued.id, "补位的是排在最前面的那个（FIFO）");

    // 4. 依次结算完 → Promise.all 拿回 5 个结果
    for (const [index, call] of state.calls.entries()) {
      await client.send({ type: "settle", run: "r-mser-queue", callId: call.id, ...classifyAnswer(index + 2) });
    }
    state = await client.send({ type: "advance", run: "r-mser-queue" });
    assert.equal(state.state, "done", JSON.stringify(state));
    assert.equal(state.value.length, 5);
    assert.deepEqual(state.value.map((entry) => entry.answers.q), [1, 2, 3, 4, 5], "调用顺序与结果顺序一致");
  }

  // 5. 普通工具不排队（付费能力才受并发上限约束）
  {
    const state = await client.send({
      type: "begin",
      run: "r-mser-tools",
      models: MODELS,
      code: `
        const context = ${JSON.stringify(CLASSIFY_CONTEXT)};
        const calls = [1, 2, 3, 4, 5].map(() => models.classify({ provider: "p", id: "clf" }, context));
        const echoed = await tools.echo({ n: calls.length });
        return echoed;
      `,
      tools: [{ name: "echo", description: "Echo the argument back" }],
    });
    assert.equal(state.state, "idle");
    assert.equal(state.calls.filter((call) => call.target === "tool").length, 1, "普通工具照旧立刻登记");
    assert.equal(state.calls.filter((call) => call.target === "internal").length, 4);
    assert.equal(state.queuedCalls.length, 1);
  }

  // 6. 脚本结束时还没排到的调用：永不启动，结果里是 cancelled（不是空任务）
  {
    const state = await client.send({
      type: "begin",
      run: "r-mser-end",
      models: MODELS,
      code: `
        const context = ${JSON.stringify(CLASSIFY_CONTEXT)};
        for (let i = 0; i < 5; i++) models.classify({ provider: "p", id: "clf" }, context);
        return "done";
      `,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    assert.equal(state.value, "done");
    assert.equal(state.calls.length, 0, "终止时没有可执行的调用");
    assert.equal(state.queuedCalls.length, 0);
    assert.equal(state.dropped.length, 5, "5 个未结算的承诺都进 dropped（驱动方按 ownership 取消）");
    assert.deepEqual(
      state.details.calls.map((row) => [row.name, row.status]),
      Array.from({ length: 5 }, () => ["models.classify", "cancelled"]),
      "没启动的调用也要在 details 里交代为 cancelled（上游同形）",
    );
  }

  await client.end();
  return {
    name: "model-serial",
    ok: true,
    checks: [
      "queue-not-flag",
      "queued-settle-noop",
      "fifo-release",
      "call-order",
      "tools-not-queued",
      "ended-while-queued-cancelled",
    ],
  };
}
