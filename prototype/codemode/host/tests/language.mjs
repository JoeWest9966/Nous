// #161 阶段 4（p4b）：djs 与 QuickJS 的语言差异**证据**（票 §10.1 最后一条）。
// 台账在 `docs/codemode.md` §5（宿主小节）与 `PROTOTYPE README`；这里的每一组断言就是
// 台账里那一行的夹具：合法的差异（不是 bug）也要有判据，否则「合法」只是散文。
//
// 纪律：差异**不隐瞒**（`Intl`/`Temporal`/timers 就是没有），也不当 bug（缺了不补、
// 多出来不删）；判定线是「不改变脚本语义里模型可依赖的部分 / 工具调用身份与顺序 /
// 输出与 store 的可观察结果 / snapshot 确定性」。
import assert from "node:assert/strict";
import { HostClient } from "./driver.mjs";

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  await client.hello();

  // 1. 永远 strict（QuickJS 的 sloppy 面在 djs 里不存在）
  {
    const state = await client.send({
      type: "begin",
      run: "r-lang-strict",
      code: `
        const out = {};
        try { undeclaredName = 1; out.implicitGlobal = "no-error"; } catch (e) { out.implicitGlobal = e.name; }
        out.plainThis = (function () { return typeof this; })();
        try { Object.freeze([1]).push(2); } catch (e) { out.frozenWrite = e.name; }
        out.fnConstructorThis = (Function("return this")()) === globalThis;
        return out;
      `,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    assert.deepEqual(state.value, {
      implicitGlobal: "ReferenceError",
      plainThis: "undefined",
      frozenWrite: "TypeError",
      fnConstructorThis: true,
    });
    // `with` 是语法错误（sloppy 专属语法）
    const withError = await client.send({
      type: "begin",
      run: "r-lang-with",
      code: "with ({}) {}",
    });
    assert.equal(withError.type, "error");
    assert.equal(withError.code, "engine_syntax", JSON.stringify(withError));
  }

  // 2. `eval` 永远是**间接** eval：看不见调用者的局部变量（QuickJS 直接 eval 能看见）
  {
    const state = await client.send({
      type: "begin",
      run: "r-lang-eval",
      code: `
        function f() { var local = 41; return eval("typeof local"); }
        return [f(), eval("1+1")];
      `,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    assert.deepEqual(state.value, ["undefined", 2], "间接 eval：局部变量不可见，但表达式照常求值");
  }

  // 3. 缺席的宿主面（不是语言残缺：Code Mode 本来就不给 I/O）
  {
    const state = await client.send({
      type: "begin",
      run: "r-lang-missing",
      code: `
        return {
          Intl: typeof Intl, Temporal: typeof Temporal,
          SharedArrayBuffer: typeof SharedArrayBuffer, Atomics: typeof Atomics,
          ShadowRealm: typeof ShadowRealm, structuredClone: typeof structuredClone,
          fetch: typeof fetch, setTimeout: typeof setTimeout,
          defineGetter: typeof ({}).__defineGetter__, regexpDollar: typeof RegExp.$1,
          anchor: typeof "".anchor,
        };
      `,
    });
    assert.equal(state.state, "done");
    for (const [name, type] of Object.entries(state.value)) {
      assert.equal(type, "undefined", `${name} 必须是 undefined（台账里登记的缺席面）`);
    }
  }

  // 4. 保留的 host-like 全局与 Annex B 少数成员（跟 QuickJS 的选择一致）
  {
    const state = await client.send({
      type: "begin",
      run: "r-lang-present",
      code: `
        return {
          queueMicrotask: typeof queueMicrotask, atob: typeof atob, btoa: typeof btoa,
          performance: typeof performance, console: typeof console.log,
          escape: typeof escape, unescape: typeof unescape, substr: typeof "".substr,
          now: typeof performance.now(),
        };
      `,
    });
    assert.equal(state.state, "done");
    assert.deepEqual(state.value, {
      queueMicrotask: "function",
      atob: "function",
      btoa: "function",
      performance: "object",
      console: "function",
      escape: "function",
      unescape: "function",
      substr: "function",
      now: "number",
    });
  }

  // 5. 比 QuickJS 新的内建：djs 能跑上一个 QuickJS 宿主跑不了（差异合法，不往下兼容删掉）
  {
    const state = await client.send({
      type: "begin",
      run: "r-lang-modern",
      code: `
        const out = {};
        out.toSorted = [3, 1, 2].toSorted().join("");
        out.groupBy = JSON.stringify(Object.groupBy(["aa", "b"], (s) => s.length));
        out.iterator = Iterator.from(["a", "b"]).map((x) => x.toUpperCase()).toArray().join("");
        out.fromAsync = typeof Array.fromAsync;
        out.float16 = typeof Float16Array;
        out.rawJSON = typeof JSON.rawJSON;
        out.errorIsError = typeof Error.isError;
        out.resizable = (() => { const b = new ArrayBuffer(8, { maxByteLength: 16 }); b.resize(16); return b.byteLength; })();
        { using d = { [Symbol.dispose]() { out.disposed = true; } }; out.using = "ok"; }
        out.regexpV = new RegExp("(?<w>a\\\\w+)", "v").exec("the arena").groups.w;
        return out;
      `,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    assert.deepEqual(state.value, {
      toSorted: "123",
      groupBy: '{"1":["b"],"2":["aa"]}',
      iterator: "AB",
      fromAsync: "function",
      float16: "function",
      rawJSON: "function",
      errorIsError: "function",
      resizable: 16,
      using: "ok",
      disposed: true,
      regexpV: "arena",
    });
  }

  // 6. `toLocaleString` 用固定格式（没有 Intl 数据，区域设置不影响输出）
  {
    const state = await client.send({
      type: "begin",
      run: "r-lang-locale",
      code: 'return [(1234.5).toLocaleString(), (1234.5).toLocaleString("de-DE"), new Date(0).toLocaleString("ar-EG")];',
    });
    assert.equal(state.state, "done");
    assert.equal(state.value[0], "1234.5", "固定、与 locale 无关");
    assert.equal(state.value[0], state.value[1], "换 locale 参数也不变（没有 Intl 数据）");
    assert.equal(typeof state.value[2], "string");
  }

  // 7. 没有模块 I/O：`import()` 是 rejected promise（host modules 也不给脚本开）
  {
    const state = await client.send({
      type: "begin",
      run: "r-lang-import",
      code: `
        try { await import("./tools.js"); return "loaded"; }
        catch (e) { return [e.name, e.message]; }
      `,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    assert.equal(state.value[0], "ReferenceError");
    assert.match(state.value[1], /could not load module/);
  }

  // 8. 错误文案按 QuickJS 的形状（这是**刻意对齐**，不是差异；台账里单列一行）
  {
    const state = await client.send({
      type: "begin",
      run: "r-lang-message",
      code: 'try { null.x; } catch (e) { return String(e); }',
    });
    assert.equal(state.state, "done");
    assert.equal(state.value, "TypeError: cannot read property 'x' of null", "与 QuickJS 同形（模型读错误文案）");
  }

  await client.end();
  return {
    name: "language",
    ok: true,
    checks: [
      "always-strict",
      "indirect-eval",
      "absent-host-surface",
      "present-host-globals",
      "newer-builtins",
      "locale-independent",
      "no-module-io",
      "quickjs-error-shape",
    ],
  };
}
