import { beforeEach, describe, expect, it } from "vitest"
import {
  MAX_ACTIVITY_DETAIL_CHARS,
  MAX_ACTIVITY_ITEMS,
  useActivityStore,
} from "./activity-store"

describe("activity-store — bounded retention", () => {
  beforeEach(() => {
    useActivityStore.setState({ items: [] })
  })

  it("caps stored items at MAX_ACTIVITY_ITEMS while preserving running items", () => {
    const store = useActivityStore.getState()
    const runningId = store.addItem({
      type: "ingest",
      title: "still-running.pdf",
      status: "running",
      detail: "in progress",
      filesWritten: [],
    })

    for (let i = 0; i < MAX_ACTIVITY_ITEMS + 25; i++) {
      store.addItem({
        type: "ingest",
        title: `done-${i}.pdf`,
        status: "done",
        detail: "ok",
        filesWritten: [],
      })
    }

    const items = useActivityStore.getState().items
    expect(items).toHaveLength(MAX_ACTIVITY_ITEMS)
    expect(items.some((item) => item.id === runningId && item.status === "running")).toBe(true)
    expect(items[0].title).toBe(`done-${MAX_ACTIVITY_ITEMS + 24}.pdf`)
  })

  it("trims oversized detail strings to MAX_ACTIVITY_DETAIL_CHARS keeping the latest tail", () => {
    const store = useActivityStore.getState()
    const id = store.addItem({
      type: "ingest",
      title: "huge.pdf",
      status: "running",
      detail: "a".repeat(MAX_ACTIVITY_DETAIL_CHARS + 500),
      filesWritten: [],
    })

    let item = useActivityStore.getState().items.find((i) => i.id === id)
    expect(item?.detail.length).toBe(MAX_ACTIVITY_DETAIL_CHARS)
    expect(item?.detail.startsWith("…\n")).toBe(true)

    store.appendDetail(id, "TAIL-MARKER")
    item = useActivityStore.getState().items.find((i) => i.id === id)
    expect(item?.detail.length).toBe(MAX_ACTIVITY_DETAIL_CHARS)
    expect(item?.detail.endsWith("TAIL-MARKER")).toBe(true)
  })
})
