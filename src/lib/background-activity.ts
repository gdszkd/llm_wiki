import { invoke } from "@tauri-apps/api/core"
import {
  getBackgroundQueueSummary,
  getQueueSummary as getIngestQueueSummary,
  isQueuePaused,
  subscribeBackgroundIngestSummary,
  subscribeIngestQueue,
} from "@/lib/ingest-queue"
import { getQueueSummary as getDedupQueueSummary } from "@/lib/dedup-queue"
import { isScheduledImportScanning } from "@/lib/scheduled-import"
import { isProjectFileSyncBusy } from "@/lib/project-file-sync"
import { useChatStore } from "@/stores/chat-store"
import { useResearchStore } from "@/stores/research-store"
import { useWikiStore } from "@/stores/wiki-store"

const ACTIVE_RESEARCH_STATUSES = new Set([
  "queued",
  "searching",
  "synthesizing",
  "saving",
])

const HIDDEN_HEARTBEAT_MS = 15_000

function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window
}

export function isFrontendBusy(): boolean {
  const fg = getIngestQueueSummary()
  if (fg.processing > 0 || (!isQueuePaused() && fg.pending > 0)) {
    return true
  }
  const bg = getBackgroundQueueSummary()
  if (bg.processing > 0 || bg.pending > 0) {
    return true
  }
  const dedup = getDedupQueueSummary()
  if (dedup.processing > 0 || (dedup.pending > 0 && !dedup.restoredBacklogWaiting)) {
    return true
  }
  if (isScheduledImportScanning()) {
    return true
  }
  if (isProjectFileSyncBusy()) {
    return true
  }
  if (useChatStore.getState().isStreaming) {
    return true
  }
  const researchTasks = useResearchStore.getState().tasks
  if (researchTasks.some((task) => ACTIVE_RESEARCH_STATUSES.has(task.status))) {
    return true
  }
  return false
}

export function startBackgroundActivityReporter(): () => void {
  if (!isTauriRuntime()) {
    return () => {}
  }

  let disposed = false
  let lastReported: boolean | null = null

  const push = (force = false) => {
    if (disposed) return
    const busy = isFrontendBusy()
    if (!force && busy === lastReported) return
    lastReported = busy
    void invoke("report_background_activity", { busy }).catch(() => {
      // Non-fatal; next heartbeat or transition will retry.
    })
  }

  push(true)
  const unsubIngest = subscribeIngestQueue(() => push(false))
  const unsubBgIngest = subscribeBackgroundIngestSummary(() => push(false))
  const unsubChat = useChatStore.subscribe((state, prev) => {
    if (state.isStreaming !== prev.isStreaming) push(false)
  })
  const unsubResearch = useResearchStore.subscribe((state, prev) => {
    if (state.tasks !== prev.tasks) push(false)
  })
  const timer = setInterval(() => {
    const hidden = useWikiStore.getState().windowHidden
    push(hidden)
  }, HIDDEN_HEARTBEAT_MS)

  return () => {
    disposed = true
    unsubIngest()
    unsubBgIngest()
    unsubChat()
    unsubResearch()
    clearInterval(timer)
  }
}
