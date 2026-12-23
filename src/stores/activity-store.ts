import { create } from "zustand"

export interface ActivityItem {
  id: string
  type: "ingest" | "lint" | "query"
  title: string
  status: "running" | "done" | "error"
  detail: string
  filesWritten: string[]
  createdAt: number
}

interface ActivityState {
  items: ActivityItem[]
  addItem: (item: Omit<ActivityItem, "id" | "createdAt">) => string
  updateItem: (id: string, updates: Partial<Pick<ActivityItem, "status" | "detail" | "filesWritten">>) => void
  appendDetail: (id: string, text: string) => void
  clearDone: () => void
}

export const MAX_ACTIVITY_ITEMS = 100
export const MAX_ACTIVITY_DETAIL_CHARS = 8_000

function trimActivityDetail(text: string): string {
  if (text.length <= MAX_ACTIVITY_DETAIL_CHARS) return text
  const prefix = "…\n"
  const keep = MAX_ACTIVITY_DETAIL_CHARS - prefix.length
  return prefix + text.slice(text.length - keep)
}

function pruneActivityItems(items: ActivityItem[]): ActivityItem[] {
  if (items.length <= MAX_ACTIVITY_ITEMS) return items
  const running = items.filter((item) => item.status === "running")
  if (running.length >= MAX_ACTIVITY_ITEMS) {
    return running.slice(0, MAX_ACTIVITY_ITEMS)
  }
  const remainingSlots = MAX_ACTIVITY_ITEMS - running.length
  const kept: ActivityItem[] = []
  let nonRunningCount = 0
  for (const item of items) {
    if (item.status === "running") {
      kept.push(item)
    } else if (nonRunningCount < remainingSlots) {
      kept.push(item)
      nonRunningCount += 1
    }
  }
  return kept
}

let counter = 0

export const useActivityStore = create<ActivityState>((set) => ({
  items: [],

  addItem: (item) => {
    const id = `activity-${++counter}`
    set((state) => ({
      items: pruneActivityItems([
        {
          ...item,
          detail: trimActivityDetail(item.detail),
          id,
          createdAt: Date.now(),
        },
        ...state.items,
      ]),
    }))
    return id
  },

  updateItem: (id, updates) =>
    set((state) => ({
      items: pruneActivityItems(
        state.items.map((item) =>
          item.id === id
            ? {
                ...item,
                ...updates,
                detail:
                  updates.detail !== undefined
                    ? trimActivityDetail(updates.detail)
                    : item.detail,
              }
            : item
        ),
      ),
    })),

  appendDetail: (id, text) =>
    set((state) => ({
      items: state.items.map((item) =>
        item.id === id
          ? { ...item, detail: trimActivityDetail(item.detail + text) }
          : item
      ),
    })),

  clearDone: () =>
    set((state) => ({
      items: state.items.filter((i) => i.status === "running"),
    })),
}))
