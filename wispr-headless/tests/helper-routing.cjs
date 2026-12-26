"use strict";
const { test } = require("node:test");
const assert = require("node:assert/strict");
const { EventEmitter } = require("node:events");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");

// Exercise the same helper framing and routing used inside Electron.
const cache = fs.mkdtempSync(path.join(os.tmpdir(), "wispr-routing-"));
process.on("exit", () => fs.rmSync(cache, { recursive: true, force: true }));
const context = vm.createContext({ require, Buffer, setTimeout, clearTimeout, setImmediate,
  process: { env: { XDG_CACHE_HOME: cache }, nextTick: process.nextTick, pid: process.pid, platform: process.platform } });
const source = fs.readFileSync(path.join(__dirname, "../shim.js"), "utf8");
vm.runInContext(source.slice(0, source.indexOf("// Nothing here may stop Wispr")) + `
  globalThis.testing = { createCloudRetry, createPasteRouter, gateHelper, escapeHelper, unescapeHelper, patchWisprBundle, nativeNotice, pasteContext, withCompanionIdleEnv,
    setGate(gate) { pasteGate = gate; },
    setPlatform(platform) { process.platform = platform; },
    setWantAudioIntervals(want) { wantAudioIntervals = want; helperLink?.syncIntervals?.(); },
    helper() { return helperLink; },
    onHelperReady(callback) { onHelperReady = callback; },
    settleMs: HELPER_FIRST_MESSAGE_SETTLE_MS };
`, context);
const { testing } = context;
const tick = () => new Promise((resolve) => setImmediate(resolve));

test("Wispr's retry notice is handled automatically while queued recording stays independent", async () => {
  const sent = [], retried = [];
  let finish;
  const retry = testing.createCloudRetry((message) => sent.push(message), (notice) => {
    retried.push(notice);
    return new Promise((resolve) => { finish = resolve; });
  }, 20);
  assert.equal(retry.notice({ type: "TranscriptionError" }), false);
  retry.start(1);
  retry.recording();
  const notice = { type: "TranscriptionError", actions: [{ callback: "retry_last_text" }] };
  assert.equal(retry.notice(notice), true);
  retry.status("error");
  await new Promise((resolve) => setTimeout(resolve, 30));
  assert.equal(retried.length, 1, "status and notification schedule one retry");
  assert.equal(retried[0], notice);
  assert.equal(sent[0].value, "retryWaiting");
  assert.equal(sent[0].attempt, 1);
  assert.equal(sent[0].retryAfterMs, 20);
  assert.equal(sent[0].reason, "network_error");
  assert.equal(sent.at(-1).value, "retrying");
  assert.equal(sent.at(-1).reason, "network_error");
  retry.status("retrying");
  retry.status("idle");
  assert.equal(retry.active, 1, "idle before the async paste finishes cannot release queued audio");
  finish({ status: "formatted", text: "retry result" });
  await tick();
  assert.equal(sent.at(-1).value, "idle");
  assert.equal(sent.at(-1).attempt, 1);
  retry.start(2); retry.notice(notice); retry.close();
  await new Promise((resolve) => setTimeout(resolve, 10));
  assert.equal(retried.length, 1, "closing cancels automatic retries");
});

test("NoInternet notices report offline retry reason even when error status arrives first", async () => {
  const sent = [];
  const retry = testing.createCloudRetry((message) => sent.push(message), async () => ({
    status: "formatted",
    text: "back online",
  }), 25);
  retry.start(1);
  retry.recording();
  retry.status("error");
  assert.equal(sent[0].value, "retryWaiting");
  assert.equal(sent[0].reason, "network_error");
  assert.equal(retry.notice({ type: "NoInternet" }), true);
  assert.equal(sent[1].value, "retryWaiting");
  assert.equal(sent[1].reason, "offline");
  await new Promise((resolve) => setTimeout(resolve, 45));
  const running = sent.find((m) => m.value === "retrying");
  assert.ok(running);
  assert.equal(running.reason, "offline");
  assert.equal(sent.at(-1).value, "idle");
  retry.close();
});

test("silent Retry failures repeat, stale processing does not stop Retry, and a new job cancels the timer", async () => {
  const retried = [];
  let finish;
  const retry = testing.createCloudRetry(() => {}, () => {
    retried.push(retry.active);
    if (retried.length === 2) return new Promise((resolve) => { finish = resolve; });
    retry.status("processing");
    retry.status("idle");
    return { status: "error", text: "" };
  }, 2);
  retry.start(1);
  retry.status("error");
  await new Promise((resolve) => setTimeout(resolve, 30));
  assert.deepEqual(retried, [1, 1]);
  retry.status("error");
  retry.start(2);
  finish({ status: "formatted", text: "late old result" });
  await new Promise((resolve) => setTimeout(resolve, 30));
  assert.deepEqual(retried, [1, 1]);
  retry.close();
});

test("Retry exceptions recover and successful empty results settle while submit-only intent remains valid", async () => {
  for (const submit of [false, true]) {
    const sent = [];
    let attempts = 0;
    const retry = testing.createCloudRetry((event) => sent.push(event), async () => {
      if (++attempts === 1) throw new Error("transient failure");
      return { status: "formatted", text: "", submit };
    }, 2);
    retry.start(1); retry.recording(); retry.status("error");
    await new Promise((resolve) => setTimeout(resolve, 30));
    assert.equal(attempts, 2);
    assert.equal(retry.active, null);
    assert.equal(sent.at(-1).value, submit ? "idle" : "empty");
    assert.deepEqual(sent.filter((event) => event.value === "retrying").map((event) => event.attempt), [1, 2]);
    retry.close();
  }
});

test("a pending Retry survives late idle and processing statuses and cancellation ignores its late result", async () => {
  let attempts = 0, finish;
  const sent = [];
  const retry = testing.createCloudRetry((event) => sent.push(event), () => {
    attempts++;
    return new Promise((resolve) => { finish = resolve; });
  }, 5);
  retry.start(1); retry.recording(); retry.status("error");
  retry.status("processing"); retry.status("idle");
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal(attempts, 1);
  retry.status("dismissed");
  finish({ status: "formatted", text: "cancelled" });
  await tick();
  assert.equal(retry.active, null);
  assert.equal(sent.at(-1).value, "dismissed");
  retry.close();
});

test("an older idle status cannot release a queued invocation before its recorder starts", () => {
  const sent = [];
  const retry = testing.createCloudRetry((event) => sent.push(event), () => {});
  retry.start(1); retry.recording(); retry.status("idle");
  retry.start(2); retry.status("idle");
  assert.equal(retry.active, 2);
  assert.equal(sent.length, 1);
  retry.recording(); retry.status("idle");
  assert.equal(sent.length, 2);
  assert.equal(sent[1].id, 2);
  retry.close();
});

test("an empty local result stops automatic retries without cancelling a cloud request still processing", async () => {
  const sent = [], retried = [];
  const retry = testing.createCloudRetry((event) => sent.push(event), () => retried.push(true), 5);
  retry.start(1); retry.recording(); retry.status("error");
  retry.noSpeech(1);
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal(retried.length, 0);
  assert.equal(sent.at(-1).value, "empty");
  assert.equal(retry.active, null);
  retry.start(2); retry.recording(); retry.status("processing");
  retry.noSpeech(1);
  assert.equal(retry.active, 2, "an older empty result cannot settle the next job");
  retry.noSpeech(2);
  assert.equal(retry.active, 2, "an in-flight cloud request may still return words");
  retry.status("error");
  assert.equal(retry.active, null);
  assert.equal(sent.at(-1).id, 2);
  assert.equal(sent.at(-1).value, "empty");
  retry.close();
});

test("Wispr's empty-transcription notice is terminal and never schedules Retry", async () => {
  const sent = [];
  const retry = testing.createCloudRetry((event) => sent.push(event), () => assert.fail("retrying empty audio"), 5);
  retry.start(1); retry.recording(); retry.status("error");
  assert.equal(retry.notice({ type: "TranscriptionEmpty" }), true);
  assert.equal(retry.active, null);
  assert.equal(sent.at(-1).value, "empty");
  await new Promise((resolve) => setTimeout(resolve, 20));
  retry.start(2);
  assert.equal(retry.notice({ type: "TranscriptionEmpty" }), false, "an older notification cannot release the next invocation before it records");
  assert.equal(retry.active, 2);
  retry.close();
});

for (const bundle of (process.env.WISPR_TEST_BUNDLES ?? "").split(":").filter(Boolean)) {
  test(`the shipped Retry button waits for its paste and reports the outcome: ${bundle}`, async () => {
    const patched = testing.patchWisprBundle(fs.readFileSync(bundle, "utf8"));
    const handler = /globalThis\.wisprHeadlessRetryLastText=(async\(\)=>\{.*?)(?=,\[[\w$]+\.[\w$]+\.RetryLastTextInHistory\])/.exec(patched);
    assert.ok(handler, "the actual Retry handler is exposed as an awaitable function");
    const history = /const\[[\w$]+,[\w$]+\]=await\(0,([\w$]+)\.([\w$]+)\)\(\)/.exec(handler[1]);
    const paste = /;await\(0,([\w$]+)\.([\w$]+)\)\(/.exec(handler[1]);
    assert.ok(history); assert.ok(paste);
    let pasted = false, settled = false, finishPaste;
    const env = {
      [history[1]]: { [history[2]]: async () => ["formatted", "retry transcript"] },
      [paste[1]]: { [paste[2]]: async (status, text) => {
        assert.equal(status, "formatted"); assert.equal(text, "retry transcript");
        pasted = true;
        await new Promise((resolve) => { finishPaste = resolve; });
      } },
      wisprHeadlessSubmitIntent: () => true,
    };
    const retry = vm.runInNewContext(`(${handler[1]})`, env);
    const result = retry().then((result) => { settled = true; return result; });
    await tick();
    assert.equal(pasted, true);
    assert.equal(settled, false, "queued audio must wait for the final paste");
    finishPaste();
    assert.deepEqual(JSON.parse(JSON.stringify(await result)), { status: "formatted", text: "retry transcript", submit: true });
    const intent = /globalThis\.wisprHeadlessSubmitIntent=\(\)=>!!([\w$]+)\.ZZ\.shouldPressEnterAfterPaste/.exec(patched);
    assert.ok(intent, "submit intent is read in the paste module's own scope");
    assert.equal(vm.runInNewContext(intent[0], { [intent[1]]: { ZZ: { shouldPressEnterAfterPaste: true } } })(), true);
  });

  test(`the shipped bundle retains correlation and spoken Enter on both insertion paths: ${bundle}`, () => {
    const patched = testing.patchWisprBundle(fs.readFileSync(bundle, "utf8"));
    new vm.Script(patched);
    // Newer Wispr releases append notification fields after `body`; the
    // shim's injected fields remain a stable prefix, so close that prefix for
    // the isolated serializer assertion below.
    const payload = /\{\.\.\.(\w+)\.(Lm?)\[(\w+)\.Eg\.VoidDictation\],body:(\w+),callbackOperationId:__wisprDictationUUID\?\?globalThis\.wisprHeadlessPasteUUID\?\.\(\),dictationSubmit:!!__wisprDictationSubmit/.exec(patched);
    assert.ok(payload, "the copy message carries the exact originating UUID");
    const payloadObject = `${payload[0]}}`;
    const env = { [payload[1]]: { [payload[2]]: { VoidDictation: { component: "voidDictation" } } }, [payload[3]]: { Eg: { VoidDictation: "VoidDictation" } }, [payload[4]]: "completed text", __wisprDictationUUID: "original-session", __wisprDictationSubmit: true };
    const notice = vm.runInNewContext(`(${payloadObject})`, env);
    assert.equal(notice.callbackOperationId, "original-session");
    assert.equal(notice.body, "completed text");
    assert.equal(notice.dictationSubmit, true);
    env.__wisprDictationUUID = undefined;
    assert.equal(vm.runInNewContext(`(${payloadObject})`, env).callbackOperationId, undefined, "unrelated extension pastes cannot reuse a dictation session");
    const deferred = /__wisprDeferredCopy&&globalThis\.wisprHeadlessVoidDictation\?\.\((\w+),((?:void 0,)*)(\w+)\.ZZ\.uuid,(\w+)\)/.exec(patched);
    assert.ok(deferred, "pre-helper copy waits for Wispr's final formatted text and Enter decision");
    let copied;
    vm.runInNewContext(deferred[0], { __wisprDeferredCopy: true, wisprHeadlessVoidDictation(...args) { copied = args; }, [deferred[1]]: "completed text", [deferred[3]]: { ZZ: { uuid: "original-session", shouldPressEnterAfterPaste: false } }, [deferred[4]]: true });
    assert.equal(copied[0], "completed text", "copy uses the just-computed text");
    assert.deepEqual(copied.slice(-2), ["original-session", true], "copy uses the just-computed decision before Wispr updates its shared state");
    // Use Wispr's real generated serializer, which rejects non-string values
    // in logAttributes before anything can reach the helper or paste hook.
    const converter = /class (\w+)\{static toHelperAPI\(/.exec(patched);
    assert.ok(converter);
    const converterBody = patched.slice(converter.index);
    const converterEnd = /\},\d+\([^)]*\)\{/.exec(converterBody);
    assert.ok(converterEnd);
    const native = vm.runInNewContext(converterBody.slice(0, converterEnd.index) + `;${converter[1]};`);
    const wirePaste = (attributes) => ({ HelperAPIRequest: { uuid: "paste-request", PasteText: { payload: { text: "completed text", pasteId: "paste-id", logAttributes: attributes } } } });
    assert.throws(() => native.helperAPIToJson(wirePaste({ transcriptEntityUuid: "original-session", dictationSubmit: true })), /Invalid value/);
    const correlation = /(\w+)\?\{transcriptEntityUuid:\1,dictationSubmit:String\(!!(\w+)\.ZZ\.shouldPressEnterAfterPaste\)\}:"dictation"===(\w+)\.kind\?\{transcriptEntityUuid:\3\.transcriptEntityUUID,dictationSubmit:String\(!!\2\.ZZ\.shouldPressEnterAfterPaste\)\}:void 0/.exec(patched);
    assert.ok(correlation, "ordinary helper pastes carry their owner's UUID");
    for (const submit of [true, false]) for (const uuid of [undefined, "original-session"]) {
      const attributes = vm.runInNewContext(correlation[0], { [correlation[1]]: uuid, [correlation[2]]: { ZZ: { shouldPressEnterAfterPaste: submit } }, [correlation[3]]: { kind: "dictation", transcriptEntityUUID: "original-session" } });
      assert.equal(attributes.transcriptEntityUuid, "original-session");
      const serialized = native.helperAPIToJson(wirePaste(attributes));
      const payload = JSON.parse(serialized).HelperAPIRequest.PasteText.payload;
      const sent = [];
      const router = testing.createPasteRouter((message) => sent.push(message), () => true);
      router.start("original-session");
      router.route(payload, () => {});
      assert.equal(sent.length, 1);
      assert.equal(sent[0].submit, submit, "the actual patched bundle's Enter intent reaches the API request");
      router.delivered({ request: sent[0].request, applied: true });
    }
    assert.match(patched, /globalThis\.wisprHeadlessTextBoxInfo=\w+;/);
    const noWords = /(\["empty","raw_transcript","formatted","fallback"\]\.includes\((\w+)\.status\)&&!(\w+)&&!String\((\w+)\?\?""\)\.trim\(\)&&globalThis\.wisprHeadlessEmpty\?\.\((\w+)\.ZZ\.uuid\));/.exec(patched);
    assert.ok(noWords, "successful no-output results are checked by actual text, not just Wispr's status label");
    for (const [status, text, submit, expected] of [
      ["raw_transcript", "", false, 1],
      ["raw_transcript", " \n\t", false, 1],
      ["formatted", "", false, 1],
      ["fallback", null, false, 1],
      ["raw_transcript", "words", false, 0],
      ["error", "", false, 0],
      ["timeout", "", false, 0],
      ["processing", "", false, 0],
      ["formatted", "", true, 0],
    ]) {
      const ended = [];
      vm.runInNewContext(noWords[1], {
        [noWords[2]]: { status }, [noWords[3]]: submit, [noWords[4]]: text,
        [noWords[5]]: { ZZ: { uuid: "raw-empty-session" } },
        wisprHeadlessEmpty: (uuid) => ended.push(uuid),
      });
      assert.equal(ended.length, expected, `status=${status}, text=${JSON.stringify(text)}, submit=${submit}`);
      if (expected) assert.equal(ended[0], "raw-empty-session");
    }
    const empty = /(\w+)\|\|(\w+)\.status===(\w+)\.nf\.Empty(?:\|\|(\w+))?\?\(globalThis\.wisprHeadlessEmpty\?\.\((\w+)\.ZZ\.uuid\),/.exec(patched);
    assert.ok(empty, "Wispr's actual no-output branch reports its UUID without a paste request");
    for (const [formatterEmpty, status, expected] of [[false, "empty", 1], [true, "formatted", 1], [false, "formatted", 0]]) {
      const ended = [];
      const env = { [empty[1]]: formatterEmpty, [empty[2]]: { status }, [empty[3]]: { nf: { Empty: "empty" } }, [empty[5]]: { ZZ: { uuid: "empty-session" } }, wisprHeadlessEmpty: (uuid) => ended.push(uuid) };
      if (empty[4]) env[empty[4]] = false;
      vm.runInNewContext(empty[0] + "true):false", env);
      assert.equal(ended.length, expected);
      if (expected) assert.equal(ended[0], "empty-session");
    }
    const noAudio = /return (globalThis\.wisprHeadlessEmpty\?\.\((\w+)\.ZZ\.uuid\),(\w+)\(\)\.warn\("No audio data received, skipping recording done"\))/.exec(patched);
    assert.ok(noAudio, "zero audio reports completion before Wispr clears its dictation state");
    const ended = [];
    vm.runInNewContext(noAudio[1], { [noAudio[2]]: { ZZ: { uuid: "no-audio-session" } }, [noAudio[3]]: () => ({ warn() {} }), wisprHeadlessEmpty: (uuid) => ended.push(uuid) });
    assert.deepEqual(ended, ["no-audio-session"]);
  });
}

test("Wispr's custom copy notification preserves its transcript for the Rust UI", () => {
  const notice = testing.nativeNotice({ type: "VoidDictation", variant: "custom", component: "voidDictation", body: "kept text" }, "en-US");
  assert.equal(notice.op, "recover");
  assert.equal(notice.text, "kept text");
});

test("keys go to a new helper only once Wispr reads it, and not to one that exited", async () => {
  const helper = new EventEmitter(), fd = new EventEmitter();
  helper.stdin = { write() { return true; } };
  helper.stdio = [helper.stdin, null, null, fd];
  let readied = 0;
  testing.onHelperReady(() => readied++);
  testing.gateHelper(helper);
  const link = testing.helper();
  assert.equal(link.ready, false, "Wispr may not listen yet");
  const frame = (message) => testing.escapeHelper(JSON.stringify(message)) + "|";
  fd.emit("data", frame({ HelperAPIRequest: { uuid: "first", AccessibilityStatus: { payload: {} } } }));
  assert.equal(link.ready, false, "the first message only starts the settle time");
  await new Promise((resolve) => setTimeout(resolve, testing.settleMs + 50));
  assert.equal(link.ready, true);
  assert.equal(readied, 1, "deferred presses are replayed once");
  const injected = [];
  fd.on("data", (chunk) => injected.push(JSON.parse(testing.unescapeHelper(String(chunk).slice(0, -1)))));
  link.inject(90, true);
  assert.equal(injected[0].HelperAPIRequest.KeypressEvent.payload.key, 90);
  helper.emit("exit");
  assert.equal(testing.helper(), null);
  testing.onHelperReady(null);
});

test("a late native paste failure keeps its UUID across async recovery callbacks", async () => {
  const helper = new EventEmitter(), fd = new EventEmitter();
  helper.stdin = { write() { return true; } };
  helper.stdio = [helper.stdin, null, null, fd];
  testing.setGate(() => false);
  testing.gateHelper(helper);
  const frame = (message) => testing.escapeHelper(JSON.stringify(message)) + "|";
  helper.stdin.write(frame({ HelperAPIRequest: { uuid: "request", PasteText: { payload: { pasteId: "old-paste", logAttributes: { transcriptEntityUuid: "original-session" }, text: "old text" } } } }));
  let observed;
  fd.on("data", () => { observed = Promise.resolve().then(() => testing.pasteContext.getStore()); });
  fd.emit("data", frame({ HelperAPIRequest: { uuid: "outcome", PasteOutcome: { payload: { pasteId: "old-paste", success: false } } } }));
  assert.equal(await observed, "original-session");
});

test("a failed helper paste and its subsequent copy prompt deliver only once", () => {
  const sent = [], results = [];
  const router = testing.createPasteRouter((message) => sent.push(message), () => true);
  router.start("dict-1");
  router.route({ transcriptEntityUUID: "dict-1", text: "kept" }, (result) => results.push(result));
  router.route({ transcriptEntityUUID: "dict-1", text: "kept" }, (result) => results.push(result));
  assert.equal(sent.length, 1);
  router.delivered({ request: sent[0].request, applied: false, error: "Original input closed" });
  assert.equal(results.length, 2);
  router.route({ transcriptEntityUUID: "dict-1", text: "kept" }, (result) => results.push(result));
  assert.equal(sent.length, 1);
  assert.equal(results[2].error, "Original input closed");
});

test("only correlated dictations go through the broker and retain submit intent", () => {
  const sent = [], results = [];
  const router = testing.createPasteRouter((message) => sent.push(message), () => true);
  router.start("dict-1");
  for (let i = 0; i < 300; i++) router.start(`newer-${i}`);
  assert.equal(router.route({ text: "unrelated paste" }, () => assert.fail()), false);
  assert.equal(router.route({ transcriptEntityUUID: "other", text: "old paste" }, () => assert.fail()), false);
  assert.equal(router.route({ logAttributes: { transcriptEntityUuid: "dict-1" }, text: "a+b|c", submit: true }, (result) => results.push(result)), true);
  assert.equal(sent[0].uuid, "dict-1");
  assert.equal(sent[0].text, "a+b|c");
  assert.equal(sent[0].submit, true);
  router.delivered({ request: sent[0].request, fallback: true, applied: false });
  router.delivered({ request: sent[0].request, applied: true });
  assert.equal(results.length, 1);
  assert.equal(results[0].fallback, true);
});

test("daemon loss and timeouts never authorize a global paste", async () => {
  const results = [];
  const router = testing.createPasteRouter(() => {}, () => true, 5);
  router.start("dict-1");
  router.route({ transcriptEntityUUID: "dict-1", text: "lost" }, (result) => results.push(result));
  await new Promise((resolve) => setTimeout(resolve, 15));
  assert.equal(results.length, 1);
  assert.equal(results[0].applied, false);
  assert.equal(results[0].fallback, undefined);
  router.route({ transcriptEntityUUID: "dict-1", text: "lost again" }, (result) => results.push(result));
  router.disconnected();
  assert.equal(results.length, 2);
  assert.equal(results[1].fallback, undefined);
});

test("helper pastes preserve framing on fallback and emit acknowledged outcomes for direct delivery", async () => {
  const writes = [], messages = [];
  const helper = new EventEmitter();
  const fd = new EventEmitter();
  const stdin = { write(chunk, done) { writes.push(String(chunk)); done?.(); return true; } };
  helper.stdin = stdin;
  helper.stdio = [stdin, null, null, fd];
  testing.gateHelper(helper);
  const frame = (message) => testing.escapeHelper(JSON.stringify(message)) + "|";
  fd.on("data", (chunk) => {
    const message = JSON.parse(testing.unescapeHelper(String(chunk).slice(0, -1)));
    messages.push(message);
    if (message.HelperAPIRequest?.PasteOutcome) {
      stdin.write(frame({ HelperAPIResponse: { uuid: message.HelperAPIRequest.uuid, ACK: true } }));
      // Wispr's follow-up key would otherwise act on whichever app has focus.
      stdin.write(frame({ HelperAPIRequest: { uuid: "enter", SimulateKeyPress: { payload: { keycode: 36, flags: [] } } } }));
    }
  });
  let complete;
  testing.setGate((_payload, done) => { complete = done; return true; });
  const paste = frame({ HelperAPIRequest: { uuid: "request-1", PasteText: { payload: { text: "a+b|c", pasteId: "paste-1" } } } });
  stdin.write(paste);
  assert.equal(writes.length, 0);
  complete({ fallback: true });
  assert.equal(writes[0], paste);
  writes.length = 0;
  stdin.write(paste);
  complete({ applied: true });
  await tick();
  assert.equal(writes.length, 0, "no paste, outcome ACK, or follow-up key reaches the native helper");
  assert.equal(messages[0].HelperAPIResponse.uuid, "request-1");
  const outcome = messages.find((m) => m.HelperAPIRequest?.PasteOutcome)?.HelperAPIRequest.PasteOutcome.payload;
  assert.equal(outcome.success, true);
  assert.equal(outcome.pasteId, "paste-1");
  testing.setGate(() => false);
  stdin.write(paste);
  assert.equal(writes[0], paste, "ordinary native pastes remain intact");
});

test("macOS helper idle monitors use a 30s mic-holder cadence and gate StartAllIntervals on mute/pause prefs", async () => {
  const prevPlatform = context.process.platform;
  testing.setPlatform("darwin");
  testing.setWantAudioIntervals(null);
  try {
    const writes = [], responses = [];
    const helper = new EventEmitter();
    const fd = new EventEmitter();
    const stdin = { write(chunk, done) { writes.push(JSON.parse(testing.unescapeHelper(String(chunk).slice(0, -1)))); done?.(); return true; } };
    helper.stdin = stdin;
    helper.stdio = [stdin, null, null, fd];
    testing.gateHelper(helper);
    const frame = (message) => testing.escapeHelper(JSON.stringify(message)) + "|";
    fd.on("data", (chunk) => responses.push(JSON.parse(testing.unescapeHelper(String(chunk).slice(0, -1)))));

    // Idle mic-holders monitor omits cadenceMs -> shim sets 30s; active meeting cadence (500ms) and disable pass unchanged.
    stdin.write(frame({ HelperAPIRequest: { uuid: "m1", SetMicrophoneHoldersMonitor: { payload: { enabled: true } } } }));
    stdin.write(frame({ HelperAPIRequest: { uuid: "m2", SetMicrophoneHoldersMonitor: { payload: { enabled: true, cadenceMs: 500 } } } }));
    stdin.write(frame({ HelperAPIRequest: { uuid: "m3", SetMicrophoneHoldersMonitor: { payload: { enabled: false } } } }));
    assert.equal(writes[0].HelperAPIRequest.SetMicrophoneHoldersMonitor.payload.cadenceMs, 30000);
    assert.equal(writes[1].HelperAPIRequest.SetMicrophoneHoldersMonitor.payload.cadenceMs, 500);
    assert.equal(writes[2].HelperAPIRequest.SetMicrophoneHoldersMonitor.payload.cadenceMs, undefined);

    // Companion launches with its audio/parent intervals already active, so
    // suppressing startup StartAllIntervals sends StopAllIntervals to cancel
    // them and replies to Wispr with a synthetic ACK.
    writes.length = 0;
    stdin.write(frame({ HelperAPIRequest: { uuid: "i1", StartAllIntervals: true } }));
    await tick();
    assert.equal(writes.length, 1, "suppressing startup StartAllIntervals sends StopAllIntervals");
    assert.equal(writes[0].HelperAPIRequest.StopAllIntervals, true);
    const initialStopUuid = writes[0].HelperAPIRequest.uuid;
    const responsesAfterInit = responses.length;
    fd.emit("data", frame({ HelperAPIResponse: { uuid: initialStopUuid, ACK: true } }));
    assert.equal(responses.length, responsesAfterInit, "internal startup StopAllIntervals ACK does not leak to Wispr");
    assert.deepEqual(responses.at(-1), { HelperAPIResponse: { uuid: "i1", ACK: true } });

    // Enabling mute/pause sends StartAllIntervals to the helper and hides its internal ACK from Wispr.
    const responsesBefore = responses.length;
    testing.setWantAudioIntervals(true);
    assert.equal(writes.length, 2);
    assert.equal(writes[1].HelperAPIRequest.StartAllIntervals, true);
    const startUuid = writes[1].HelperAPIRequest.uuid;
    fd.emit("data", frame({ HelperAPIResponse: { uuid: startUuid, ACK: true } }));
    assert.equal(responses.length, responsesBefore, "internal StartAllIntervals ACK does not leak to Wispr");

    // Turning mute/pause off stops the helper intervals again.
    testing.setWantAudioIntervals(false);
    assert.equal(writes.length, 3);
    assert.equal(writes[2].HelperAPIRequest.StopAllIntervals, true);
    const stopUuid = writes[2].HelperAPIRequest.uuid;
    fd.emit("data", frame({ HelperAPIResponse: { uuid: stopUuid, ACK: true } }));
    assert.equal(responses.length, responsesBefore, "internal StopAllIntervals ACK does not leak to Wispr");

    // StopAllIntervals while already stopped returns a synthetic ACK without writing to the helper.
    stdin.write(frame({ HelperAPIRequest: { uuid: "i2", StopAllIntervals: true } }));
    await tick();
    assert.equal(writes.length, 3);
    assert.deepEqual(responses.at(-1), { HelperAPIResponse: { uuid: "i2", ACK: true } });
    helper.emit("exit");
  } finally {
    testing.setWantAudioIntervals(null);
    testing.setPlatform(prevPlatform);
  }
});

test("withCompanionIdleEnv injects DYLD_INSERT_LIBRARIES on macOS without clobbering existing entries", () => {
  const dummyDylib = path.join(cache, "libwispr-companion-idle.dylib");
  fs.writeFileSync(dummyDylib, "");
  const macCtx = vm.createContext({ require, Buffer, setTimeout, clearTimeout, setImmediate,
    process: { env: { XDG_CACHE_HOME: cache, KEEP_VAR: "1" }, nextTick: process.nextTick, pid: process.pid, platform: "darwin" } });
  const patchedSource = source.slice(0, source.indexOf("// Nothing here may stop Wispr"))
    .replace("@companionIdleDylib@", dummyDylib);
  vm.runInContext(patchedSource + "\nglobalThis.withCompanionIdleEnv = withCompanionIdleEnv;\n", macCtx);

  const [args1, opts1] = macCtx.withCompanionIdleEnv([["--flag"], { env: { FOO: "bar" } }]);
  assert.deepEqual([...args1], ["--flag"]);
  assert.equal(opts1.env.FOO, "bar");
  assert.equal(opts1.env.DYLD_INSERT_LIBRARIES, dummyDylib);

  const [args2, opts2] = macCtx.withCompanionIdleEnv([{ env: { DYLD_INSERT_LIBRARIES: "/other.dylib" } }]);
  assert.deepEqual([...args2], []);
  assert.equal(opts2.env.DYLD_INSERT_LIBRARIES, `${dummyDylib}:/other.dylib`);

  const [, opts3] = macCtx.withCompanionIdleEnv([["--arg"]]);
  assert.equal(opts3.env.KEEP_VAR, "1");
  assert.equal(opts3.env.DYLD_INSERT_LIBRARIES, dummyDylib);

  macCtx.process.platform = "linux";
  const linuxRest = [["--flag"], { env: { FOO: "bar" } }];
  assert.equal(macCtx.withCompanionIdleEnv(linuxRest), linuxRest);
});
