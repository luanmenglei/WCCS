import assert from "node:assert/strict";
import { test } from "node:test";
import { advanceSession, api, ApiError } from "./api";

test("login and authenticated writes stop at a redirect and keep the outcome unknown", async (t) => {
  const requests: RequestInit[] = [];
  let redirected = true;
  t.mock.method(
    globalThis,
    "fetch",
    async (_url: string, init: RequestInit) => {
      requests.push(init);
      return redirected
        ? { type: "opaqueredirect" }
        : Response.json({ accepted: true });
    },
  );
  t.after(() => advanceSession());
  advanceSession("synthetic-binding");
  for (const path of ["login", "devices"]) {
    await assert.rejects(api(path, {}, "synthetic-csrf"), (error: unknown) => {
      return (
        error instanceof ApiError &&
        error.status === 0 &&
        error.message.includes("重定向")
      );
    });
  }
  redirected = false;
  assert.deepEqual(await api("devices", {}, "synthetic-csrf"), {
    accepted: true,
  });
  assert.equal(requests.length, 3);
  for (const init of requests) {
    assert.equal(init.mode, "same-origin");
    assert.equal(init.redirect, "manual");
  }
});
