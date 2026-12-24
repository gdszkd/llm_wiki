/**
 * Node-fallback contract for tauri-fetch.
 *
 * In production (Tauri webview) `getHttpFetch()` returns the
 * `@tauri-apps/plugin-http` fetch so CORS-unfriendly endpoints work.
 * In tests / SSR / storybook `window` is undefined and we must route
 * through `globalThis.fetch` instead.
 *
 * A previous implementation `.catch()`ed the dynamic import — which
 * never fires because the import SUCCEEDS under Node but the plugin's
 * internals touch `window` later at call time. The fix is to detect
 * the Node env BEFORE importing. This test pins that behavior so the
 * fallback doesn't regress silently (you'd only notice via a vitest
 * run crash with "window is not defined").
 */
import { describe, it, expect, vi } from "vitest"
import {
  createTauriPluginFetch,
  getHttpFetch,
  isFetchNetworkError,
  withProxyTlsSettings,
} from "./tauri-fetch"

describe("withProxyTlsSettings", () => {
  it("enables invalid-certificate acceptance only for an active proxy", () => {
    const init = withProxyTlsSettings(
      { method: "POST" },
      {
        enabled: true,
        url: "http://proxy.corp:8080",
        bypassLocal: true,
        acceptInvalidCerts: true,
      },
    )
    expect(init).toMatchObject({
      method: "POST",
      danger: { acceptInvalidCerts: true },
    })
  })

  it("does not weaken TLS when the proxy is disabled or invalid", () => {
    const original = { method: "GET" } as const
    expect(withProxyTlsSettings(original, {
      enabled: false,
      url: "http://proxy.corp:8080",
      bypassLocal: true,
      acceptInvalidCerts: true,
    })).toBe(original)
    expect(withProxyTlsSettings(original, {
      enabled: true,
      url: "not-a-url",
      bypassLocal: true,
      acceptInvalidCerts: true,
    })).toBe(original)
  })

  it("preserves other plugin danger settings", () => {
    const init = withProxyTlsSettings(
      {
        danger: { acceptInvalidHostnames: true },
      } as RequestInit & { danger: { acceptInvalidHostnames: boolean } },
      {
        enabled: true,
        url: "https://proxy.corp:443",
        bypassLocal: false,
        acceptInvalidCerts: true,
      },
    )
    expect(init?.danger).toEqual({
      acceptInvalidHostnames: true,
      acceptInvalidCerts: true,
    })
  })
})

describe("getHttpFetch — Node fallback", () => {
  it("returns a callable function under Node (typeof window === undefined)", async () => {
    expect(typeof window).toBe("undefined")
    const fn = await getHttpFetch()
    expect(typeof fn).toBe("function")
  })

  it("does not throw 'window is not defined' when invoked under Node", async () => {
    const fn = await getHttpFetch()
    // Hit a guaranteed-fail address so we don't make a real network
    // request — the point is to prove the fetch fn can be CALLED
    // without the plugin's browser-only globals blowing up. A real
    // network error or a fetch rejection is fine; a ReferenceError
    // for `window` is the regression we're catching.
    try {
      await fn("http://127.0.0.1:1/", { method: "GET" })
    } catch (err) {
      if (err instanceof ReferenceError && /window/i.test(err.message)) {
        throw new Error(
          `Node fallback regressed — getHttpFetch() returned something that touches window: ${err.message}`,
        )
      }
      // Any other error (ECONNREFUSED / TypeError) is expected and fine.
    }
  })

  it("is cached: two calls return the same function reference", async () => {
    const a = await getHttpFetch()
    const b = await getHttpFetch()
    expect(a).toBe(b)
  })
})

describe("isFetchNetworkError", () => {
  it("recognizes WebKit 'Load failed'", () => {
    const err = new Error("Load failed")
    expect(isFetchNetworkError(err)).toBe(true)
  })

  it("recognizes Chromium TypeError", () => {
    const err = new TypeError("Failed to fetch")
    expect(isFetchNetworkError(err)).toBe(true)
  })

  it("rejects AbortError (user cancel) — retries there would loop the cancellation", () => {
    const err = new Error("The user aborted a request.")
    err.name = "AbortError"
    expect(isFetchNetworkError(err)).toBe(false)
  })

  it("rejects non-Error values (null / string / undefined)", () => {
    expect(isFetchNetworkError(null)).toBe(false)
    expect(isFetchNetworkError("oops")).toBe(false)
    expect(isFetchNetworkError(undefined)).toBe(false)
  })

  it("matches generic 'network error' substring for less-common backends", () => {
    const err = new Error("there was a network error while connecting")
    expect(isFetchNetworkError(err)).toBe(true)
  })
})

describe("createTauriPluginFetch — abort listener & stream lifecycle cleanup", () => {
  it("detaches all AbortSignal listeners once a streaming response finishes (EOF)", async () => {
    const calls: string[] = []
    let readCount = 0
    const invokeFn = vi.fn(async (cmd: string) => {
      calls.push(cmd)
      if (cmd === "plugin:http|fetch") return 101
      if (cmd === "plugin:http|fetch_send") {
        return {
          status: 200,
          statusText: "OK",
          url: "http://127.0.0.1:3425/v1/chat/completions",
          headers: [["content-type", "text/event-stream"]],
          rid: 202,
        }
      }
      if (cmd === "plugin:http|fetch_read_body") {
        readCount += 1
        if (readCount === 1) {
          return new Uint8Array([104, 105, 0]) // "hi" + continue(0)
        }
        return new Uint8Array([1]) // EOF(1)
      }
      return undefined
    })

    const controller = new AbortController()
    const addSpy = vi.spyOn(controller.signal, "addEventListener")
    const removeSpy = vi.spyOn(controller.signal, "removeEventListener")

    const tauriFetch = createTauriPluginFetch(invokeFn as never)
    const res = await tauriFetch("http://127.0.0.1:3425/v1/chat/completions", {
      method: "POST",
      body: JSON.stringify({ hello: "world" }),
      signal: controller.signal,
    })

    expect(await res.text()).toBe("hi")
    expect(addSpy).toHaveBeenCalledTimes(2)
    expect(removeSpy).toHaveBeenCalledTimes(2)

    // Aborting later must NOT send stale fetch_cancel or fetch_cancel_body IPCs.
    controller.abort()
    expect(calls).not.toContain("plugin:http|fetch_cancel")
    expect(calls).not.toContain("plugin:http|fetch_cancel_body")
  })

  it("detaches listeners and drops the Rust body once on reader.cancel()", async () => {
    const calls: string[] = []
    const invokeFn = vi.fn(async (cmd: string) => {
      calls.push(cmd)
      if (cmd === "plugin:http|fetch") return 11
      if (cmd === "plugin:http|fetch_send") {
        return {
          status: 200,
          statusText: "OK",
          url: "http://127.0.0.1:3425/v1/chat/completions",
          headers: [],
          rid: 22,
        }
      }
      if (cmd === "plugin:http|fetch_read_body") {
        return new Uint8Array([65, 0])
      }
      return undefined
    })

    const controller = new AbortController()
    const addSpy = vi.spyOn(controller.signal, "addEventListener")
    const removeSpy = vi.spyOn(controller.signal, "removeEventListener")

    const tauriFetch = createTauriPluginFetch(invokeFn as never)
    const res = await tauriFetch("http://127.0.0.1:3425/v1/chat/completions", {
      method: "POST",
      body: "{}",
      signal: controller.signal,
    })
    const reader = res.body!.getReader()
    await reader.read()
    await reader.cancel()
    reader.releaseLock()

    expect(addSpy).toHaveBeenCalledTimes(2)
    expect(removeSpy).toHaveBeenCalledTimes(2)
    expect(calls.filter((c) => c === "plugin:http|fetch_cancel_body")).toHaveLength(1)
  })

  it("drops null-body (204) Rust handles immediately without leaking listeners", async () => {
    const calls: string[] = []
    const invokeFn = vi.fn(async (cmd: string) => {
      calls.push(cmd)
      if (cmd === "plugin:http|fetch") return 31
      if (cmd === "plugin:http|fetch_send") {
        return {
          status: 204,
          statusText: "No Content",
          url: "http://127.0.0.1:3425/ok",
          headers: [],
          rid: 32,
        }
      }
      return undefined
    })

    const controller = new AbortController()
    const addSpy = vi.spyOn(controller.signal, "addEventListener")
    const removeSpy = vi.spyOn(controller.signal, "removeEventListener")

    const tauriFetch = createTauriPluginFetch(invokeFn as never)
    const res = await tauriFetch("http://127.0.0.1:3425/ok", {
      method: "GET",
      signal: controller.signal,
    })

    expect(res.status).toBe(204)
    expect(res.body).toBeNull()
    expect(addSpy).toHaveBeenCalledTimes(1)
    expect(removeSpy).toHaveBeenCalledTimes(1)
    expect(calls).toContain("plugin:http|fetch_cancel_body")
  })

  it("drops the Rust body and rejects when aborted while fetch_send is resolving", async () => {
    const calls: string[] = []
    const controller = new AbortController()
    const invokeFn = vi.fn(async (cmd: string) => {
      calls.push(cmd)
      if (cmd === "plugin:http|fetch") return 41
      if (cmd === "plugin:http|fetch_send") {
        // Simulate abort arriving right as fetch_send resolves with a 204 response.
        controller.abort()
        return {
          status: 204,
          statusText: "No Content",
          url: "http://127.0.0.1:3425/ok",
          headers: [],
          rid: 42,
        }
      }
      return undefined
    })

    const addSpy = vi.spyOn(controller.signal, "addEventListener")
    const removeSpy = vi.spyOn(controller.signal, "removeEventListener")

    const tauriFetch = createTauriPluginFetch(invokeFn as never)
    await expect(
      tauriFetch("http://127.0.0.1:3425/ok", {
        method: "GET",
        signal: controller.signal,
      }),
    ).rejects.toThrow("Request cancelled")

    expect(addSpy).toHaveBeenCalledTimes(1)
    expect(removeSpy).toHaveBeenCalledTimes(1)
    expect(calls).toContain("plugin:http|fetch_cancel_body")
  })
})
