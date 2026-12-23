import type { ConversationDelta } from '../../services/types'
import type { AppState } from '../types'

export function applyConversationDeltaEffects(
  deltas: ConversationDelta[],
  get: () => AppState
): void {
  let rehydrate = false
  let sessionDeleted = false

  for (const delta of deltas) {
    if (delta.kind === 'sessionDeleted') {
      sessionDeleted = true
    } else if (delta.kind === 'rehydrateRequired') {
      rehydrate = true
    }
  }

  if (sessionDeleted) {
    const activeSessionId = get().activeSessionId
    if (activeSessionId) {
      get().handleSessionDeleted(activeSessionId, { notifyUser: true })
    }
    return
  }

  if (rehydrate && get().activeSessionId) {
    void get().returnToLatestConversation()
  }
}
