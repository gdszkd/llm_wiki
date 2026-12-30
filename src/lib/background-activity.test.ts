import { beforeEach, describe, expect, it, vi } from "vitest"

const mocks = vi.hoisted(() => ({
  fgSummary: { pending: 0, processing: 0, done: 0, failed: 0, stopped: 0, total: 0 },
  bgSummary: { projectCount: 0, pending: 0, processing: 0, failed: 0, stopped: 0, total: 0 },
  queuePaused: false,
  dedupSummary: {
    pending: 0,
    processing: 0,
    failed: 0,
    total: 0,
    restoredBacklogWaiting: false,
  },
  scheduledScanning: false,
  fileSyncBusy: false,
  chatStreaming: false,
  researchTasks: [] as Array<{ status: string }>,
}))

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn().mockResolvedValue(undefined),
}))

vi.mock("@/lib/ingest-queue", () => ({
  getQueueSummary: () => mocks.fgSummary,
  getBackgroundQueueSummary: () => mocks.bgSummary,
  isQueuePaused: () => mocks.queuePaused,
  subscribeIngestQueue: () => () => {},
  subscribeBackgroundIngestSummary: () => () => {},
}))

vi.mock("@/lib/dedup-queue", () => ({
  getQueueSummary: () => mocks.dedupSummary,
}))

vi.mock("@/lib/scheduled-import", () => ({
  isScheduledImportScanning: () => mocks.scheduledScanning,
}))

vi.mock("@/lib/project-file-sync", () => ({
  isProjectFileSyncBusy: () => mocks.fileSyncBusy,
}))

vi.mock("@/stores/chat-store", () => ({
  useChatStore: {
    getState: () => ({ isStreaming: mocks.chatStreaming }),
    subscribe: () => () => {},
  },
}))

vi.mock("@/stores/research-store", () => ({
  useResearchStore: {
    getState: () => ({ tasks: mocks.researchTasks }),
    subscribe: () => () => {},
  },
}))

vi.mock("@/stores/wiki-store", () => ({
  useWikiStore: {
    getState: () => ({ windowHidden: true }),
  },
}))

import { isFrontendBusy } from "./background-activity"

describe("isFrontendBusy", () => {
  beforeEach(() => {
    mocks.fgSummary = { pending: 0, processing: 0, done: 0, failed: 0, stopped: 0, total: 0 }
    mocks.bgSummary = { projectCount: 0, pending: 0, processing: 0, failed: 0, stopped: 0, total: 0 }
    mocks.queuePaused = false
    mocks.dedupSummary = {
      pending: 0,
      processing: 0,
      failed: 0,
      total: 0,
      restoredBacklogWaiting: false,
    }
    mocks.scheduledScanning = false
    mocks.fileSyncBusy = false
    mocks.chatStreaming = false
    mocks.researchTasks = []
  })

  it("returns false when all queues and tasks are idle", () => {
    expect(isFrontendBusy()).toBe(false)
  })

  it("ignores paused foreground pending tasks but reports processing", () => {
    mocks.fgSummary.pending = 3
    mocks.queuePaused = true
    expect(isFrontendBusy()).toBe(false)

    mocks.fgSummary.processing = 1
    expect(isFrontendBusy()).toBe(true)

    mocks.fgSummary.processing = 0
    mocks.queuePaused = false
    expect(isFrontendBusy()).toBe(true)
  })

  it("reports background queue pending or processing tasks", () => {
    mocks.bgSummary.pending = 2
    expect(isFrontendBusy()).toBe(true)

    mocks.bgSummary.pending = 0
    mocks.bgSummary.processing = 1
    expect(isFrontendBusy()).toBe(true)
  })

  it("ignores restored dedup backlog waiting for manual resume", () => {
    mocks.dedupSummary.pending = 4
    mocks.dedupSummary.restoredBacklogWaiting = true
    expect(isFrontendBusy()).toBe(false)

    mocks.dedupSummary.restoredBacklogWaiting = false
    expect(isFrontendBusy()).toBe(true)

    mocks.dedupSummary.pending = 0
    mocks.dedupSummary.processing = 1
    expect(isFrontendBusy()).toBe(true)
  })

  it("reports scheduled import, file sync, chat streaming, and active research", () => {
    mocks.scheduledScanning = true
    expect(isFrontendBusy()).toBe(true)
    mocks.scheduledScanning = false

    mocks.fileSyncBusy = true
    expect(isFrontendBusy()).toBe(true)
    mocks.fileSyncBusy = false

    mocks.chatStreaming = true
    expect(isFrontendBusy()).toBe(true)
    mocks.chatStreaming = false

    mocks.researchTasks = [{ status: "done" }, { status: "error" }]
    expect(isFrontendBusy()).toBe(false)

    mocks.researchTasks = [{ status: "synthesizing" }]
    expect(isFrontendBusy()).toBe(true)
  })
})
