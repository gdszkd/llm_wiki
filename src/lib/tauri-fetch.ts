/**
 * Shared HTTP helpers routed through Tauri's Rust-backed plugin so
 * third-party endpoints that don't set browser-friendly CORS headers
 * still work. Every part of the app that hits a user-configured URL
 * (LLM chat, embedding, web search, anything new) should import from
 * here rather than call `fetch` directly.
 *
 * Why it matters:
 *  - MiniMax's /anthropic endpoint: CORS allow-headers omits x-api-key
 *  - Volcengine Ark /api/coding/v3: CORS omits Authorization entirely
 *  - Any enterprise / on-prem gateway that doesn't anticipate browser
 *    origins — a common shape across domestic Chinese clouds
 *
 * In unit tests (vitest / node), the plugin's browser-only globals
 * aren't available; `getHttpFetch` lazily imports and falls back to
 * `globalThis.fetch` so helper functions in this file can be imported
 * from any environment without crashing at module load.
 */

import { useWikiStore } from "@/stores/wiki-store"
import { isProxyActive, type ProxyConfig } from "@/lib/proxy-config"

let pluginFetchPromise: Promise<typeof globalThis.fetch> | null = null

/**
 * True when running outside a browser / webview (vitest, SSR, any
 * Node-based tooling). The Tauri plugin is importable in Node
 * (resolution succeeds) but its internals reach for `window` at call
 * time, so we must avoid invoking it — guard BEFORE the dynamic
 * import rather than trying to .catch() an error that happens later.
 */
const isNodeEnv = typeof window === "undefined"

type PluginRequestInit = RequestInit & {
  maxRedirections?: number
  connectTimeout?: number
  proxy?: unknown
  danger?: {
    acceptInvalidCerts?: boolean
    acceptInvalidHostnames?: boolean
  }
}

type TauriInvokeFn = <T>(cmd: string, args?: Record<string, unknown>) => Promise<T>

interface TauriFetchSendResult {
  status: number
  statusText: string
  url: string
  headers: [string, string][]
  rid: number
}

const ERROR_REQUEST_CANCELLED = "Request cancelled"
const NULL_BODY_STATUSES = new Set([101, 103, 204, 205, 304])

function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window
}

export function withProxyTlsSettings(
  init: RequestInit | undefined,
  proxy: ProxyConfig,
): PluginRequestInit | undefined {
  if (!isProxyActive(proxy) || proxy.acceptInvalidCerts !== true) return init
  const pluginInit = init as PluginRequestInit | undefined
  return {
    ...pluginInit,
    danger: {
      ...pluginInit?.danger,
      acceptInvalidCerts: true,
    },
  }
}

/**
 * Serialize the request body and open the Rust-side HTTP request in an
 * isolated helper frame so `Request`, `ArrayBuffer`, and the temporary
 * `number[]` payload go out of scope immediately after `plugin:http|fetch`
 * resolves and can never be captured by downstream `ReadableStream` or
 * `Response` closures in WebKit / JSC.
 */
async function openTauriHttpRequest(
  invokeFn: TauriInvokeFn,
  input: RequestInfo | URL,
  init: PluginRequestInit | undefined,
): Promise<number> {
  const {
    signal,
    maxRedirections,
    connectTimeout,
    proxy,
    danger,
    ...requestInit
  } = init ?? {}
  if (signal?.aborted) {
    throw new Error(ERROR_REQUEST_CANCELLED)
  }

  const headers = init?.headers ? new Headers(init.headers) : new Headers()

  const req = new Request(input, requestInit)
  const buffer = await req.arrayBuffer()
  const data = buffer.byteLength !== 0 ? Array.from(new Uint8Array(buffer)) : null

  // Preserve headers synthesized by Request (such as multipart boundaries)
  // without clobbering caller-supplied headers.
  for (const [key, value] of req.headers) {
    if (!headers.get(key)) {
      headers.set(key, value)
    }
  }

  const mappedHeaders: [string, string][] = Array.from(headers.entries()).map(
    ([name, val]) => [name, typeof val === "string" ? val : String(val)],
  )

  if (signal?.aborted) {
    throw new Error(ERROR_REQUEST_CANCELLED)
  }

  return invokeFn<number>("plugin:http|fetch", {
    clientConfig: {
      method: req.method,
      url: req.url,
      headers: mappedHeaders,
      data,
      maxRedirections,
      connectTimeout,
      proxy,
      danger,
    },
  })
}

function defineTauriResponseMetadata(
  res: Response,
  url: string,
  responseHeaders: [string, string][],
): Response {
  Object.defineProperty(res, "url", { value: url, writable: false })
  Object.defineProperty(res, "headers", {
    value: new Headers(responseHeaders),
    writable: false,
  })
  // Avoid `res.clone.bind(res)` so each Response does not own a closure that
  // strongly captures itself across the JSC / WebCore DOM wrapper boundary.
  Object.defineProperty(res, "clone", {
    value: function clone(this: Response): Response {
      const cloned = Response.prototype.clone.call(this)
      return defineTauriResponseMetadata(cloned, url, responseHeaders)
    },
  })
  return res
}

/**
 * Leak-safe JS transport over `tauri-plugin-http`'s Rust IPC commands.
 *
 * `@tauri-apps/plugin-http@2.5.9`'s built-in JS shim attaches two `abort`
 * listeners to `init.signal` that are never removed (one capturing the
 * `ReadableStreamDefaultController`), keeps the serialized request payload
 * (`Array.from(new Uint8Array(buffer))`) in the same async scope as the
 * stream closures, and binds `res.clone` to `res`. Under WKWebView that pins
 * every `FetchResponse`, `ReadableStream`, `AbortSignal`, and large base64
 * request payload in `WebKit Malloc` across long background ingest runs.
 *
 * This wrapper talks to the exact same `plugin:http|*` Rust commands while:
 *  1. Isolating request payload serialization before creating the stream.
 *  2. Removing both `abort` listeners deterministically as soon as
 *     `fetch_send` finishes and when the body stream closes, errors, or cancels.
 *  3. Dropping unused/null-body Rust handles and swallowing already-dropped
 *     cancel rejections instead of emitting unhandled rejections.
 */
export function createTauriPluginFetch(
  invokeFn: TauriInvokeFn,
): typeof globalThis.fetch {
  return async function tauriPluginFetch(
    input: RequestInfo | URL,
    init?: RequestInit,
  ): Promise<Response> {
    const pluginInit = init as PluginRequestInit | undefined
    const signal = pluginInit?.signal
    const rid = await openTauriHttpRequest(invokeFn, input, pluginInit)

    const cancelRequest = () => {
      void Promise.resolve(invokeFn("plugin:http|fetch_cancel", { rid })).catch(() => {})
    }

    if (signal?.aborted) {
      cancelRequest()
      throw new Error(ERROR_REQUEST_CANCELLED)
    }

    const onSendAbort = () => {
      cancelRequest()
    }
    signal?.addEventListener("abort", onSendAbort, { once: true })

    let sendResult: TauriFetchSendResult
    try {
      sendResult = await invokeFn<TauriFetchSendResult>("plugin:http|fetch_send", {
        rid,
      })
    } finally {
      signal?.removeEventListener("abort", onSendAbort)
    }

    const { status, statusText, url, headers: responseHeaders, rid: responseRid } = sendResult

    let bodyDropped = false
    const dropBodyOnce = () => {
      if (bodyDropped) return
      bodyDropped = true
      void Promise.resolve(
        invokeFn("plugin:http|fetch_cancel_body", { rid: responseRid }),
      ).catch(() => {})
    }

    if (signal?.aborted) {
      dropBodyOnce()
      throw new Error(ERROR_REQUEST_CANCELLED)
    }

    let body: ReadableStream<Uint8Array> | null
    if (NULL_BODY_STATUSES.has(status)) {
      dropBodyOnce()
      body = null
    } else {
      let streamEnded = false
      let onBodyAbort: (() => void) | undefined
      const detachBodyAbort = () => {
        if (signal && onBodyAbort) {
          signal.removeEventListener("abort", onBodyAbort)
          onBodyAbort = undefined
        }
      }

      body = new ReadableStream<Uint8Array>({
        start: (controller) => {
          if (signal?.aborted) {
            streamEnded = true
            controller.error(ERROR_REQUEST_CANCELLED)
            dropBodyOnce()
            return
          }
          if (signal) {
            onBodyAbort = () => {
              detachBodyAbort()
              if (!streamEnded) {
                streamEnded = true
                try {
                  controller.error(ERROR_REQUEST_CANCELLED)
                } catch {
                  // Stream was already closed/errored.
                }
              }
              dropBodyOnce()
            }
            signal.addEventListener("abort", onBodyAbort, { once: true })
          }
        },
        pull: async (controller) => {
          if (streamEnded) return
          let raw: ArrayBuffer | Uint8Array | number[]
          try {
            raw = await invokeFn<ArrayBuffer | Uint8Array | number[]>(
              "plugin:http|fetch_read_body",
              { rid: responseRid },
            )
          } catch (err) {
            detachBodyAbort()
            if (!streamEnded) {
              streamEnded = true
              try {
                controller.error(err)
              } catch {
                // Stream already closed/errored.
              }
            }
            dropBodyOnce()
            return
          }

          if (streamEnded) return
          const dataUint8 = raw instanceof Uint8Array ? raw : new Uint8Array(raw)
          if (dataUint8.byteLength === 0) {
            detachBodyAbort()
            streamEnded = true
            controller.close()
            return
          }
          const lastByte = dataUint8[dataUint8.byteLength - 1]
          if (lastByte === 1) {
            detachBodyAbort()
            streamEnded = true
            controller.close()
            return
          }
          controller.enqueue(dataUint8.slice(0, dataUint8.byteLength - 1))
        },
        cancel: () => {
          detachBodyAbort()
          streamEnded = true
          dropBodyOnce()
        },
      })
    }

    const res = new Response(body, { status, statusText })
    return defineTauriResponseMetadata(res, url, responseHeaders)
  }
}

/**
 * Returns a fetch function that routes through Tauri's HTTP plugin in
 * production, falling back to the platform's native fetch in non-Tauri
 * environments (tests / SSR / storybook). Call this once per request:
 *
 *   const httpFetch = await getHttpFetch()
 *   const response = await httpFetch(url, opts)
 *
 * The promise is cached, so repeated calls don't re-import the plugin.
 */
export function getHttpFetch(): Promise<typeof globalThis.fetch> {
  if (!pluginFetchPromise) {
    if (isNodeEnv || !isTauriRuntime()) {
      // Bind so `this === globalThis` — Node's fetch requires it.
      pluginFetchPromise = Promise.resolve(globalThis.fetch.bind(globalThis))
    } else {
      pluginFetchPromise = import("@tauri-apps/api/core")
        .then((m) => {
          const pluginFetch = createTauriPluginFetch(m.invoke)
          const configuredFetch: typeof globalThis.fetch = (input, init) => {
            // Read at request time so changing Network settings takes effect
            // immediately. The option is deliberately scoped to the proxy
            // toggle; disabling the proxy restores normal TLS verification.
            const proxy = useWikiStore.getState().proxyConfig
            const requestInit = withProxyTlsSettings(init, proxy)
            return pluginFetch(input, requestInit)
          }
          return configuredFetch
        })
        .catch(() => globalThis.fetch.bind(globalThis))
    }
  }
  return pluginFetchPromise
}

/**
 * Detect fetch-level network failures across Tauri's different webview
 * backends. Each platform phrases the same failure class differently:
 *
 *   macOS / iOS (WebKit):       Error,  message === "Load failed"
 *   Windows    (Edge WebView2): TypeError, message === "Failed to fetch"
 *   Linux      (WebKitGTK):     Error,  message === "Load failed"
 *
 * They all collapse DNS / TLS / connection-refused / CORS-preflight
 * into a single opaque error with no structured detail. The only
 * reliable cross-platform signal is "not an AbortError AND one of
 * these generic network error shapes", which this helper centralizes.
 */
export function isFetchNetworkError(err: unknown): boolean {
  if (!(err instanceof Error)) return false
  if (err.name === "AbortError") return false
  // Chromium / Edge WebView2
  if (err.name === "TypeError") return true
  // WebKit (macOS / Linux GTK)
  if (err.message === "Load failed") return true
  // Chromium mid-stream drop
  if (err.message === "Failed to fetch") return true
  if (err.message.includes("network error")) return true
  return false
}
