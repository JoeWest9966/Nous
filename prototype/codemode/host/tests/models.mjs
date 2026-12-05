// #161 阶段 3：`models.*`（票 §4.9）。
// 判据：catalog 三个 global 从 run 的 catalog 快照答（headers 不外泄）；`models.classify` /
// `generateImages` 呈现成**内部工具** `pi.codemode.models.*` 的 durable 视图（参数只带
// provider/id + context，脚本伪造的 headers/baseUrl 不出去）；能力缺席 / 模型不存在 / 上下文
// 形状不对，在起嵌套任务之前就拒绝成真实错误（不是静默成功、也不留空任务）；provider 的
// 真实失败由内部工具的结果如实回传（带 errorMessage 的值）；大于 4 个在飞调用标 waiting。
import assert from "node:assert/strict";
import { HostClient } from "./driver.mjs";

const PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg==";

const MODELS = {
  chat: [
    { provider: "p", id: "c1", name: "Chat One", headers: { authorization: "secret" } },
    { provider: "p", id: "c2" },
  ],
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

function textOf(state) {
  return state.result.map((item) => item.text).join("\n");
}

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  await client.hello();

  // 1. catalog：类型过滤、available 过滤、headers 外泄防护、未知类型是真错误
  {
    const state = await client.send({
      type: "begin",
      run: "r-models-catalog",
      models: MODELS,
      code: `
        const info = models.getModelOfType("chat", "p", "c1");
        const unknown = [];
        try { models.getModelsOfType("video"); } catch (e) { unknown.push(e.message); }
        try { models.getModelOfType("chat", "p"); } catch (e) { unknown.push(e.message); }
        return {
          classifiers: models.getModelsOfType("classifier").map((m) => m.id),
          available: models.getAvailableOfType("chat").map((m) => m.id),
          info, unknown,
          missing: models.getModelOfType("chat", "p", "nope"),
        };
      `,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    assert.deepEqual(state.value.classifiers, ["clf"]);
    assert.deepEqual(state.value.available, ["c1"], "available 只列配置了 auth 的模型");
    assert.equal(state.value.info.id, "c1");
    assert.equal("headers" in state.value.info, false, "catalog 不给脚本 headers（可能带凭据）");
    assert.match(state.value.unknown[0], /Unknown model type "video"/);
    assert.match(state.value.unknown[1], /expects three strings/);
    assert.equal(state.value.missing, undefined);
  }

  // 2. classify：内部工具 durable 视图（provider/id + context，脚本伪造的 headers 不出去）
  {
    let state = await client.send({
      type: "begin",
      run: "r-models-classify",
      models: MODELS,
      code: `
        return await models.classify(
          { provider: "p", id: "clf", headers: { authorization: "stolen" }, baseUrl: "http://evil" },
          ${JSON.stringify(CLASSIFY_CONTEXT)},
        );
      `,
    });
    assert.equal(state.state, "idle", JSON.stringify(state));
    assert.equal(state.calls.length, 1);
    const call = state.calls[0];
    assert.equal(call.fn, "tools.pi.codemode.models.classify", "内部工具名（callers:['tools']）");
    assert.equal(call.target, "internal");
    assert.equal(call.structured, true);
    assert.deepEqual(call.args[0].model, { provider: "p", id: "clf" }, "只带 provider/id，不带脚本伪造的 headers/baseUrl");
    assert.deepEqual(call.args[0].context, CLASSIFY_CONTEXT);
    await client.send({
      type: "settle", run: "r-models-classify", callId: call.id, ok: true,
      value: { answers: { q: true }, stopReason: "stop" },
    });
    state = await client.send({ type: "advance", run: "r-models-classify" });
    assert.equal(state.state, "done");
    assert.deepEqual(state.value, { answers: { q: true }, stopReason: "stop" });
    assert.deepEqual(state.details.calls.map((row) => row.name), ["models.classify"], "结果行用短名（去掉 pi.codemode. 前缀，上游同形）");
  }

  // 2b. generateImages：图片数会计入「脚本没展示」的提醒
  {
    let state = await client.send({
      type: "begin",
      run: "r-models-images",
      models: MODELS,
      code: `const r = await models.generateImages({ provider: "p", id: "img" }, { input: [{ type: "text", text: "a cat" }] }); return r.stopReason;`,
    });
    assert.equal(state.state, "idle");
    assert.equal(state.calls[0].fn, "tools.pi.codemode.models.generateImages");
    await client.send({
      type: "settle", run: "r-models-images", callId: state.calls[0].id, ok: true,
      value: { output: [{ type: "image", data: PNG, mimeType: "image/png" }], stopReason: "stop" },
    });
    state = await client.send({ type: "advance", run: "r-models-images" });
    assert.equal(state.state, "done");
    assert.equal(state.value, "stop");
    assert.match(textOf(state), /returned 1 image that the script did not show/);
  }

  // 3. 拒绝（真实错误 + 不留空任务）：模型不存在 / 类型不符 / 能力关闭 / 无 catalog / 上下文形状
  const refusals = [
    {
      name: "unknown-model",
      models: MODELS,
      code: `try { await models.classify({ provider: "p", id: "nope" }, ${JSON.stringify(CLASSIFY_CONTEXT)}); } catch (e) { return e.message; }`,
      match: /Unknown classifier model "p\/nope"/,
    },
    {
      name: "wrong-type",
      models: MODELS,
      code: `try { await models.classify({ provider: "p", id: "c1" }, ${JSON.stringify(CLASSIFY_CONTEXT)}); } catch (e) { return e.message; }`,
      match: /is a chat model, not a classifier model/,
    },
    {
      name: "capability-off",
      models: MODELS,
      capabilities: { models: { generateImages: false } },
      code: `try { await models.generateImages({ provider: "p", id: "img" }, { input: [{ type: "text", text: "x" }] }); } catch (e) { return e.message; }`,
      match: /capability is turned off/,
    },
    {
      name: "no-catalog",
      capabilities: { models: true },
      code: `try { await models.classify({ provider: "p", id: "clf" }, ${JSON.stringify(CLASSIFY_CONTEXT)}); } catch (e) { return e.message; }`,
      match: /no model catalog/,
    },
    {
      name: "bad-context",
      models: MODELS,
      code: 'try { await models.classify({ provider: "p", id: "clf" }, {}); } catch (e) { return e.message; }',
      match: /context\.state must be an object/,
    },
    {
      name: "no-auth",
      models: { ...MODELS, available: { ...MODELS.available, classifier: [] } },
      code: `try { await models.classify({ provider: "p", id: "clf" }, ${JSON.stringify(CLASSIFY_CONTEXT)}); } catch (e) { return e.message; }`,
      match: /has no configured auth/,
    },
  ];
  for (const [index, item] of refusals.entries()) {
    const state = await client.send({
      type: "begin",
      run: `r-models-refuse-${index}`,
      code: item.code,
      ...(item.models ? { models: item.models } : {}),
      ...(item.capabilities ? { capabilities: item.capabilities } : {}),
    });
    assert.equal(state.state, "done", `${item.name}: ${JSON.stringify(state)}`);
    assert.match(String(state.value), item.match, `${item.name}: 真实错误文案`);
    assert.equal(
      state.calls.filter((call) => call.target === "internal").length,
      0,
      `${item.name}: 被拒的调用不许留成 nested 任务`,
    );
    // 但它在结果行里交代（脚本 catch 到了这次调用），状态是 error
    const expectedName = item.code.includes("models.generateImages")
      ? "models.generateImages"
      : "models.classify";
    assert.deepEqual(
      state.details.calls.map((row) => [row.name, row.status]),
      [[expectedName, "error"]],
      `${item.name}: 被拒的调用要留痕`,
    );
  }

  // 4. 能力关闭的另一半：catalog global 没有 catalog 时也报真实错误
  {
    const state = await client.send({
      type: "begin",
      run: "r-models-no-catalog-global",
      capabilities: { models: true },
      code: 'try { models.getModelsOfType("chat"); } catch (e) { return e.message; }',
    });
    assert.equal(state.state, "done");
    assert.match(state.value, /no model catalog/);
  }

  // 5. 并发上限：第 5 个**真排队**（stage 4：不是只打 waiting；槽位空出来才放出）
  {
    let state = await client.send({
      type: "begin",
      run: "r-models-waiting",
      models: MODELS,
      code: `
        const context = ${JSON.stringify(CLASSIFY_CONTEXT)};
        return await Promise.all([1, 2, 3, 4, 5].map(() => models.classify({ provider: "p", id: "clf" }, context)));
      `,
    });
    assert.equal(state.state, "idle");
    assert.equal(state.calls.length, 4, "最多 4 个在飞（上游同数）");
    assert.equal(state.queuedCalls.length, 1, "第 5 个不进 calls（没有 nested 任务身份）");
    const queuedId = state.queuedCalls[0].id;
    assert.equal(state.calls.some((call) => call.id === queuedId), false);
    for (const [index, call] of state.calls.entries()) {
      await client.send({
        type: "settle", run: "r-models-waiting", callId: call.id, ok: true,
        value: { answers: { q: index + 1 }, stopReason: "stop" },
      });
    }
    state = await client.send({ type: "advance", run: "r-models-waiting" });
    assert.equal(state.state, "idle");
    assert.deepEqual(state.calls.map((call) => call.id), [queuedId], "FIFO 放出排队的那一个");
    assert.deepEqual(state.queuedCalls, []);
    await client.send({
      type: "settle", run: "r-models-waiting", callId: queuedId, ok: true,
      value: { answers: { q: 5 }, stopReason: "stop" },
    });
    const done = await client.send({ type: "advance", run: "r-models-waiting" });
    assert.equal(done.state, "done");
    assert.equal(done.value.length, 5);
  }

  // 6. provider 的真实失败：内部工具（structured）把带 errorMessage 的值如实交给脚本
  {
    let state = await client.send({
      type: "begin",
      run: "r-models-provider-error",
      models: MODELS,
      code: `
        const r = await models.generateImages({ provider: "p", id: "img" }, { input: [{ type: "text", text: "x" }] });
        return [r.stopReason, r.errorMessage];
      `,
    });
    await client.send({
      type: "settle", run: "r-models-provider-error", callId: state.calls[0].id, ok: true,
      value: { output: [], stopReason: "error", errorMessage: "provider says no", usage: { input: 3 } },
      toolError: true,
    });
    state = await client.send({ type: "advance", run: "r-models-provider-error" });
    assert.deepEqual(state.value, ["error", "provider says no"], "provider 的错误是值的一部分，不是静默成功");
    assert.equal(state.details.calls[0].status, "error");
  }

  // 7. `models` 命名空间的成员提示
  {
    const state = await client.send({
      type: "begin",
      run: "r-models-missing-member",
      models: MODELS,
      code: 'try { models.classfy; return "no error"; } catch (e) { return e.message; }',
    });
    assert.match(state.value, /models\.classfy does not exist/);
    assert.match(state.value, /Did you mean models\.classify\?|Available:/);
  }

  await client.end();
  return {
    name: "models",
    ok: true,
    checks: ["catalog", "classify-internal-tool", "generateImages", "refusals", "no-catalog", "model-queue", "provider-error"],
  };
}
