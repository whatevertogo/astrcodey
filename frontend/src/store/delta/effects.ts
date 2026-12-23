import type { ConversationDelta } from '../../services/types'
import type { AppState } from '../types'

export function applyConversationDeltaEffects(
  deltas: ConversationDelta[],
  get: () => AppState
): void {
  let refreshSessions = false
  let refreshExtensions = false
  let rehydrate = false
  let sessionDeleted = false

  for (const delta of deltas) {
    if (delta.kind === 'sessionDeleted') {
      sessionDeleted = true
    } else if (delta.kind === 'appendBlock' && delta.block.kind === 'user') {
      refreshSessions = true
    } else if (delta.kind === 'rehydrateRequired') {
      rehydrate = true
    } else if (delta.kind === 'extensionRegistryChanged') {
      refreshExtensions = true
    }
  }

  if (sessionDeleted) {
    const activeSessionId = get().activeSessionId
    if (activeSessionId) {
      get().handleSessionDeleted(activeSessionId, { notifyUser: true })
    }
    return
  }

  if (refreshSessions) {
    void get().refreshSessions()
  }
  if (refreshExtensions) {
    void get().refreshExtensionData()
    void get().refreshCommands()
  }
  if (rehydrate && get().activeSessionId) {
    void get().returnToLatestConversation()
  }
}
