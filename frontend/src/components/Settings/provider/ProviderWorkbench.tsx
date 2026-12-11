import { useCallback, useMemo, useState } from 'react'
import { cn, errorMessage } from '../../../lib/utils'
import * as api from '../../../services/api'
import type {
  ConfigView,
  ModelDto,
  ModelTestResult,
  ProfileView,
  ProviderSpecView,
  RemoteModelDto,
  UpdateModelOptionsRequest,
} from '../../../services/types'
import { Badge, Button, Icon, Modal } from '../../ui'
import type { RunSettingsOperation } from '../SettingsPage'
import {
  deduplicateProfileName,
  type PendingOperation,
  type SettingsFeedback,
} from '../settingsSupport'
import { AddProviderModal } from './AddProviderModal'
import { ModelConfigDrawer } from './ModelConfigDrawer'
import {
  ProviderDetailPane,
  type ProviderDraftForm,
} from './ProviderDetailPane'
import {
  ProviderSourcesSidebar,
  type ProviderSourceSummary,
} from './ProviderSourcesSidebar'

interface ProviderWorkbenchProps {
  configView: ConfigView | null
  providers: readonly ProviderSpecView[]
  operation: PendingOperation | null
  onRunOperation: RunSettingsOperation
  onSetFeedback: (feedback: SettingsFeedback | null) => void
  onRefreshConfig: () => Promise<void>
  onReload: () => Promise<boolean>
  onBumpModelRefreshKey: () => void
}

const DRAFT_KEY = 'draft:new'

function profileKey(name: string): string {
  return `profile:${name}`
}

function draftFromProfile(profile: ProfileView): ProviderDraftForm {
  return {
    key: profileKey(profile.name),
    originalName: profile.name,
    name: profile.name,
    providerKind: profile.providerKind,
    wireFormat: profile.wireFormat,
    authScheme: profile.authScheme,
    baseUrl: profile.baseUrl,
    apiKey: '',
    clearApiKey: false,
    hasSavedApiKey: profile.hasApiKey,
    apiKeyHint: profile.apiKeyHint,
    capabilities: { ...profile.capabilities },
    models: profile.models.map((m) => ({
      id: m.id,
      maxTokens: m.maxTokens ?? undefined,
      contextLimit: m.contextLimit ?? undefined,
    })),
  }
}

function isDraftModified(
  draft: ProviderDraftForm,
  saved: ProfileView | undefined
): boolean {
  if (!saved) return true
  if (
    draft.name.trim() !== saved.name ||
    draft.providerKind.trim() !== saved.providerKind ||
    draft.wireFormat !== saved.wireFormat ||
    draft.authScheme !== saved.authScheme ||
    draft.baseUrl.trim().replace(/\/+$/, '') !==
      saved.baseUrl.trim().replace(/\/+$/, '') ||
    draft.apiKey.trim().length > 0 ||
    draft.clearApiKey ||
    draft.capabilities.promptCacheKey !== saved.capabilities.promptCacheKey ||
    (draft.capabilities.promptCacheRetention ?? null) !==
      (saved.capabilities.promptCacheRetention ?? null) ||
    draft.capabilities.streamUsage !== saved.capabilities.streamUsage ||
    draft.capabilities.strictToolUse !== saved.capabilities.strictToolUse
  ) {
    return true
  }
  if (draft.models.length !== saved.models.length) return true
  return draft.models.some((model, index) => {
    const target = saved.models[index]
    return (
      !target ||
      model.id !== target.id ||
      (model.maxTokens ?? null) !== (target.maxTokens ?? null) ||
      (model.contextLimit ?? null) !== (target.contextLimit ?? null)
    )
  })
}

export function ProviderWorkbench({
  configView,
  providers,
  operation,
  onRunOperation,
  onSetFeedback,
  onRefreshConfig,
  onReload,
  onBumpModelRefreshKey,
}: ProviderWorkbenchProps) {
  const profiles = useMemo(
    () => configView?.profiles ?? [],
    [configView?.profiles]
  )
  const [selectedKey, setSelectedKey] = useState<string | null>(null)
  const [dirtyDrafts, setDirtyDrafts] = useState<
    Record<string, ProviderDraftForm>
  >({})
  const [newDraft, setNewDraft] = useState<ProviderDraftForm | null>(null)
  const [remoteModelsByProfile, setRemoteModelsByProfile] = useState<
    Record<string, RemoteModelDto[]>
  >({})
  const [testResults, setTestResults] = useState<
    Record<string, ModelTestResult>
  >({})
  const [showAddModal, setShowAddModal] = useState(false)
  const [deleteTarget, setDeleteTarget] =
    useState<ProviderSourceSummary | null>(null)
  const [editingModel, setEditingModel] = useState<{
    profileName: string
    model: ModelDto
  } | null>(null)

  const sources: ProviderSourceSummary[] = useMemo(() => {
    const items: ProviderSourceSummary[] = profiles.map((profile) => {
      const key = profileKey(profile.name)
      const draft = dirtyDrafts[key]
      const dirty = draft ? isDraftModified(draft, profile) : false
      return {
        key,
        savedName: profile.name,
        name: draft ? draft.name : profile.name,
        providerKind: draft ? draft.providerKind : profile.providerKind,
        baseUrl: draft ? draft.baseUrl : profile.baseUrl,
        modelCount: draft ? draft.models.length : profile.models.length,
        isDraft: dirty,
      }
    })
    if (newDraft) {
      items.unshift({
        key: DRAFT_KEY,
        name: newDraft.name,
        providerKind: newDraft.providerKind,
        baseUrl: newDraft.baseUrl,
        modelCount: newDraft.models.length,
        isDraft: true,
      })
    }
    return items
  }, [dirtyDrafts, newDraft, profiles])

  const activeProfileName = configView?.activeProfile
  const effectiveSelectedKey = useMemo(() => {
    if (selectedKey && sources.some((item) => item.key === selectedKey)) {
      return selectedKey
    }
    if (activeProfileName) {
      const activeKey = profileKey(activeProfileName)
      if (sources.some((item) => item.key === activeKey)) {
        return activeKey
      }
    }
    return sources[0]?.key ?? null
  }, [activeProfileName, selectedKey, sources])

  const selectedSavedProfile = useMemo(() => {
    if (!effectiveSelectedKey || effectiveSelectedKey === DRAFT_KEY) {
      return undefined
    }
    const name = effectiveSelectedKey.slice('profile:'.length)
    return profiles.find((p) => p.name === name)
  }, [effectiveSelectedKey, profiles])

  const activeDraft = useMemo(() => {
    if (!effectiveSelectedKey) return null
    if (effectiveSelectedKey === DRAFT_KEY) return newDraft
    return (
      dirtyDrafts[effectiveSelectedKey] ??
      (selectedSavedProfile ? draftFromProfile(selectedSavedProfile) : null)
    )
  }, [dirtyDrafts, effectiveSelectedKey, newDraft, selectedSavedProfile])

  const activeDraftDirty = useMemo(() => {
    if (!activeDraft) return false
    return isDraftModified(activeDraft, selectedSavedProfile)
  }, [activeDraft, selectedSavedProfile])

  const savedModelsById = useMemo(() => {
    const map = new Map<string, ModelDto>()
    for (const model of selectedSavedProfile?.models ?? []) {
      map.set(model.id, model)
    }
    return map
  }, [selectedSavedProfile])

  const busy = operation !== null
  const saving = operation?.kind === 'save-profile'
  const fetchingModels =
    operation?.kind === 'fetch-models' &&
    operation.profileName === (activeDraft?.originalName ?? activeDraft?.name)
  const testingModelKey =
    operation?.kind === 'test-model'
      ? `${operation.profileName}:${operation.modelId}`
      : null

  const updateActiveDraft = useCallback(
    (patch: Partial<ProviderDraftForm>) => {
      if (!effectiveSelectedKey || !activeDraft) return
      const next = { ...activeDraft, ...patch }
      if (effectiveSelectedKey === DRAFT_KEY) {
        setNewDraft(next)
      } else {
        setDirtyDrafts((prev) => ({
          ...prev,
          [effectiveSelectedKey]: next,
        }))
      }
      onSetFeedback(null)
    },
    [activeDraft, effectiveSelectedKey, onSetFeedback]
  )

  const handleResetOrDiscard = useCallback(() => {
    if (!effectiveSelectedKey) return
    if (effectiveSelectedKey === DRAFT_KEY) {
      setNewDraft(null)
      setSelectedKey(profiles[0] ? profileKey(profiles[0].name) : null)
    } else {
      setDirtyDrafts((prev) => {
        const next = { ...prev }
        delete next[effectiveSelectedKey]
        return next
      })
    }
    onSetFeedback(null)
  }, [effectiveSelectedKey, onSetFeedback, profiles])

  const persistDraft = useCallback(
    async (
      draftToSave: ProviderDraftForm,
      activateModelId?: string
    ): Promise<string | null> => {
      const cleanName = draftToSave.name.trim()
      const saved = await onRunOperation(
        { kind: 'save-profile', profileName: cleanName },
        async () => {
          const res = await api.upsertProfile({
            originalName: draftToSave.originalName,
            name: cleanName,
            providerKind: draftToSave.providerKind.trim(),
            wireFormat: draftToSave.wireFormat,
            authScheme: draftToSave.authScheme,
            baseUrl: draftToSave.baseUrl.trim(),
            apiKey: draftToSave.apiKey.trim() || undefined,
            clearApiKey: draftToSave.clearApiKey,
            capabilities: draftToSave.capabilities,
            models: draftToSave.models,
            activateModelId,
          })
          await onRefreshConfig()
          onBumpModelRefreshKey()

          const nextKey = profileKey(res.profileName)
          const previousName = draftToSave.originalName
          const configuredModelIds = new Set(
            draftToSave.models.map((model) => model.id)
          )
          if (draftToSave.key === DRAFT_KEY) {
            setNewDraft(null)
          } else {
            setDirtyDrafts((prev) => {
              const next = { ...prev }
              delete next[draftToSave.key]
              delete next[nextKey]
              return next
            })
          }
          if (previousName && previousName !== res.profileName) {
            setRemoteModelsByProfile((prev) => {
              if (!(previousName in prev)) return prev
              const next = { ...prev }
              next[res.profileName] = next[previousName]
              delete next[previousName]
              return next
            })
          }
          if (previousName) {
            setTestResults((prev) => {
              const oldPrefix = `${previousName}:`
              const next: Record<string, ModelTestResult> = {}
              let changed = false
              for (const [key, value] of Object.entries(prev)) {
                if (key.startsWith(oldPrefix)) {
                  const modelId = key.slice(oldPrefix.length)
                  if (configuredModelIds.has(modelId)) {
                    const nextResultKey = `${res.profileName}:${modelId}`
                    next[nextResultKey] = value
                    if (nextResultKey !== key) changed = true
                  } else {
                    changed = true
                  }
                } else {
                  next[key] = value
                }
              }
              return changed ? next : prev
            })
          }
          setSelectedKey(nextKey)
          onSetFeedback({
            kind: res.warning ? 'warning' : 'success',
            message: res.warning ?? `已保存提供商 ${res.profileName}`,
          })
          return res.profileName
        }
      )
      return saved ?? null
    },
    [onBumpModelRefreshKey, onRefreshConfig, onRunOperation, onSetFeedback]
  )

  const handleFetchModels = useCallback(async () => {
    if (!activeDraft) return
    let targetName = activeDraft.originalName ?? activeDraft.name.trim()
    if (activeDraftDirty || !activeDraft.originalName) {
      const savedName = await persistDraft(activeDraft)
      if (!savedName) return
      targetName = savedName
    }
    await onRunOperation(
      { kind: 'fetch-models', profileName: targetName },
      async () => {
        const res = await api.fetchProfileModels(targetName)
        setRemoteModelsByProfile((prev) => ({
          ...prev,
          [targetName]: res.models,
        }))
        await onRefreshConfig()
        onSetFeedback({
          kind: 'success',
          message: `从 ${targetName} 获取到 ${res.models.length} 个可用模型`,
        })
      },
      {
        onError: (err) => ({
          kind: 'error',
          message: `获取模型列表失败：${errorMessage(err)}`,
        }),
      }
    )
  }, [
    activeDraft,
    activeDraftDirty,
    onRefreshConfig,
    onRunOperation,
    onSetFeedback,
    persistDraft,
  ])

  const handleAddModel = useCallback(
    async (modelId: string) => {
      if (!activeDraft) return
      const cleanId = modelId.trim()
      if (!cleanId || activeDraft.models.some((m) => m.id === cleanId)) return
      const nextDraft: ProviderDraftForm = {
        ...activeDraft,
        models: [...activeDraft.models, { id: cleanId }],
      }
      if (!activeDraftDirty && activeDraft.originalName) {
        await persistDraft(nextDraft)
      } else {
        updateActiveDraft({ models: nextDraft.models })
      }
    },
    [activeDraft, activeDraftDirty, persistDraft, updateActiveDraft]
  )

  const handleRemoveModel = useCallback(
    async (modelId: string) => {
      if (!activeDraft) return
      const nextModels = activeDraft.models.filter((m) => m.id !== modelId)
      if (!activeDraftDirty && activeDraft.originalName) {
        await persistDraft({ ...activeDraft, models: nextModels })
      } else {
        updateActiveDraft({ models: nextModels })
      }
    },
    [activeDraft, activeDraftDirty, persistDraft, updateActiveDraft]
  )

  const handleActivateMain = useCallback(
    async (modelId: string) => {
      if (!configView || !selectedSavedProfile) return
      await onRunOperation(
        {
          kind: 'activate-selection',
          profileName: selectedSavedProfile.name,
          modelId,
        },
        async () => {
          const res = await api.updateActiveSelection(
            selectedSavedProfile.name,
            modelId,
            configView.approvalMode
          )
          await onRefreshConfig()
          onBumpModelRefreshKey()
          onSetFeedback(
            res.warning
              ? { kind: 'warning', message: res.warning }
              : {
                  kind: 'success',
                  message: `已将 ${selectedSavedProfile.name} / ${modelId} 设为全局默认模型`,
                }
          )
        }
      )
    },
    [
      configView,
      onBumpModelRefreshKey,
      onRefreshConfig,
      onRunOperation,
      onSetFeedback,
      selectedSavedProfile,
    ]
  )

  const handleTestSpecificModel = useCallback(
    async (profileName: string, modelId: string) => {
      const key = `${profileName}:${modelId}`
      await onRunOperation(
        { kind: 'test-model', profileName, modelId },
        async () => {
          const result = await api.testModel({ profileName, modelId })
          setTestResults((prev) => ({ ...prev, [key]: result }))
        },
        {
          onError: (err) => {
            setTestResults((prev) => ({
              ...prev,
              [key]: { success: false, message: errorMessage(err) },
            }))
            return null
          },
        }
      )
    },
    [onRunOperation]
  )

  const handleSaveModelOptions = useCallback(
    async (request: UpdateModelOptionsRequest) => {
      await onRunOperation(
        {
          kind: 'save-model-options',
          profileName: request.profileName,
          modelId: request.modelId,
        },
        async () => {
          const res = await api.updateModelOptions(request)
          await onRefreshConfig()
          onBumpModelRefreshKey()
          setEditingModel(null)
          onSetFeedback(
            res.warning
              ? { kind: 'warning', message: res.warning }
              : {
                  kind: 'success',
                  message: `已更新模型 ${request.modelId} 参数`,
                }
          )
        },
        { rethrow: true }
      )
    },
    [onBumpModelRefreshKey, onRefreshConfig, onRunOperation, onSetFeedback]
  )

  const handleConfirmDelete = useCallback(async () => {
    if (!deleteTarget) return
    if (!deleteTarget.savedName) {
      setNewDraft(null)
      setDeleteTarget(null)
      return
    }
    const targetName = deleteTarget.savedName
    await onRunOperation(
      { kind: 'remove-profile', profileName: targetName },
      async () => {
        const res = await api.removeProfile(targetName)
        await onRefreshConfig()
        onBumpModelRefreshKey()
        setDirtyDrafts((prev) => {
          const next = { ...prev }
          delete next[profileKey(targetName)]
          return next
        })
        setRemoteModelsByProfile((prev) => {
          if (!(targetName in prev)) return prev
          const next = { ...prev }
          delete next[targetName]
          return next
        })
        setTestResults((prev) => {
          const prefix = `${targetName}:`
          const next: Record<string, ModelTestResult> = {}
          let changed = false
          for (const [key, value] of Object.entries(prev)) {
            if (key.startsWith(prefix)) {
              changed = true
            } else {
              next[key] = value
            }
          }
          return changed ? next : prev
        })
        setDeleteTarget(null)
        onSetFeedback({
          kind: res.warning ? 'warning' : 'success',
          message: res.warning ?? `已移除提供商 ${res.removedProfileName}`,
        })
      }
    )
  }, [
    deleteTarget,
    onBumpModelRefreshKey,
    onRefreshConfig,
    onRunOperation,
    onSetFeedback,
  ])

  const openNewDraft = useCallback(
    (spec?: ProviderSpecView) => {
      const existingNames = profiles.map((p) => p.name)
      const uniqueName = deduplicateProfileName(
        spec ? spec.id : 'custom-openai',
        existingNames
      )
      const defaultEndpoint = spec
        ? (spec.endpoints.find((ep) => ep.isDefault) ?? spec.endpoints[0])
        : undefined
      setNewDraft({
        key: DRAFT_KEY,
        name: uniqueName,
        providerKind: spec ? spec.providerKind : 'openai-compatible',
        wireFormat: spec ? spec.wireFormat : 'openai_chat_completions',
        authScheme: spec ? spec.authScheme : 'bearer',
        baseUrl: defaultEndpoint?.baseUrl ?? '',
        apiKey: '',
        clearApiKey: false,
        hasSavedApiKey: false,
        capabilities: {
          promptCacheKey: spec ? spec.capabilities.promptCacheKey : false,
          promptCacheRetention: null,
          streamUsage: spec ? spec.capabilities.streamUsage : false,
          strictToolUse: spec ? spec.capabilities.strictToolUse : false,
        },
        models: spec?.defaultModel ? [{ id: spec.defaultModel }] : [],
      })
      setSelectedKey(DRAFT_KEY)
      setShowAddModal(false)
      onSetFeedback(null)
    },
    [onSetFeedback, profiles]
  )

  const handleReloadFromDisk = useCallback(async () => {
    const reloaded = await onReload()
    if (!reloaded) return
    setDirtyDrafts({})
    setRemoteModelsByProfile({})
    setTestResults({})
    setEditingModel(null)
  }, [onReload])

  const defaultModelKey = configView
    ? `${configView.activeProfile}:${configView.activeModel}`
    : ''
  const defaultModelTestResult = defaultModelKey
    ? testResults[defaultModelKey]
    : undefined

  return (
    <div className="space-y-4">
      {/* 顶部全局默认模型摘要条 */}
      <section className="grid grid-cols-1 gap-3 rounded-xl border border-border bg-surface p-4 shadow-soft md:grid-cols-[minmax(0,1fr)_auto] md:items-center">
        <div className="min-w-0 rounded-lg border border-border bg-surface-soft px-3.5 py-2.5">
          <div className="flex items-center justify-between gap-2">
            <span className="text-[12px] font-medium text-text-muted">
              全局默认模型（新会话默认继承，可在对话内按会话单独切换）
            </span>
            <Badge variant="success" dot>
              全局默认
            </Badge>
          </div>
          <div className="mt-1 flex items-center justify-between gap-2">
            <button
              type="button"
              disabled={!configView?.activeProfile}
              onClick={() => {
                if (configView?.activeProfile) {
                  setSelectedKey(profileKey(configView.activeProfile))
                }
              }}
              className={cn(
                'min-w-0 truncate text-left text-[13px]',
                configView?.activeProfile
                  ? 'font-mono font-semibold text-text-primary hover:text-accent'
                  : 'font-medium text-text-muted'
              )}
              title="点击定位到对应提供商"
            >
              {configView?.activeProfile
                ? `${configView.activeProfile} / ${configView.activeModel}`
                : '尚未配置'}
            </button>
            {configView?.activeProfile && configView?.activeModel && (
              <Button
                variant="ghost"
                className="h-7 shrink-0 px-2 text-[12px]"
                disabled={busy}
                onClick={() =>
                  void handleTestSpecificModel(
                    configView.activeProfile,
                    configView.activeModel
                  )
                }
              >
                {testingModelKey === defaultModelKey ? '测试中...' : '测试'}
              </Button>
            )}
          </div>
          {defaultModelTestResult && (
            <div
              className={cn(
                'mt-1.5 truncate rounded-md px-2 py-1 text-[12px]',
                defaultModelTestResult.success
                  ? 'bg-success-soft font-mono text-success'
                  : 'bg-danger-soft text-danger'
              )}
              title={defaultModelTestResult.message}
            >
              {defaultModelTestResult.success
                ? defaultModelTestResult.message
                : `测试失败：${defaultModelTestResult.message}`}
            </div>
          )}
        </div>

        <div className="flex justify-end">
          <Button
            variant="secondary"
            className="inline-flex h-9 items-center gap-1.5 whitespace-nowrap px-3 text-[12px]"
            disabled={busy}
            onClick={() => void handleReloadFromDisk()}
          >
            <Icon
              name="refresh"
              size={13}
              className={
                operation?.kind === 'reload' ? 'animate-spin' : undefined
              }
            />
            <span>
              {operation?.kind === 'reload' ? '重载中...' : '重载磁盘配置'}
            </span>
          </Button>
        </div>
      </section>

      {/* 左-右双栏工作台（借鉴 AstrBot） */}
      <div className="grid min-h-[540px] grid-cols-1 overflow-hidden rounded-xl border border-border bg-surface shadow-soft lg:grid-cols-[268px_minmax(0,1fr)]">
        <ProviderSourcesSidebar
          sources={sources}
          selectedKey={effectiveSelectedKey}
          activeProfile={configView?.activeProfile ?? ''}
          disabled={busy}
          onSelect={(key) => {
            setSelectedKey(key)
            onSetFeedback(null)
          }}
          onOpenAddModal={() => setShowAddModal(true)}
          onRequestDelete={(source) => {
            if (!source.savedName) {
              setNewDraft(null)
              setSelectedKey(profiles[0] ? profileKey(profiles[0].name) : null)
            } else {
              setDeleteTarget(source)
            }
          }}
        />

        <ProviderDetailPane
          draft={activeDraft}
          providers={providers}
          savedModelsById={savedModelsById}
          availableModels={
            selectedSavedProfile
              ? (remoteModelsByProfile[selectedSavedProfile.name] ?? [])
              : []
          }
          activeProfile={configView?.activeProfile ?? ''}
          activeModel={configView?.activeModel ?? ''}
          isDirty={activeDraftDirty}
          saving={saving}
          busy={busy}
          fetchingModels={fetchingModels}
          testingModelKey={testingModelKey}
          testResults={testResults}
          onChange={updateActiveDraft}
          onSave={() => {
            if (activeDraft) {
              void persistDraft(activeDraft)
            }
          }}
          onResetOrDiscard={handleResetOrDiscard}
          onRequestDelete={() => {
            if (!activeDraft) return
            setDeleteTarget({
              key: activeDraft.key,
              savedName: activeDraft.originalName,
              name: activeDraft.name,
              providerKind: activeDraft.providerKind,
              baseUrl: activeDraft.baseUrl,
              modelCount: activeDraft.models.length,
              isDraft: activeDraftDirty,
            })
          }}
          onFetchModels={() => void handleFetchModels()}
          onAddModel={(id) => void handleAddModel(id)}
          onRemoveModel={(id) => void handleRemoveModel(id)}
          onActivateMain={(id) => void handleActivateMain(id)}
          onTestModel={(id) => {
            if (selectedSavedProfile) {
              void handleTestSpecificModel(selectedSavedProfile.name, id)
            }
          }}
          onConfigureModel={(model) => {
            if (selectedSavedProfile) {
              setEditingModel({ profileName: selectedSavedProfile.name, model })
            }
          }}
        />
      </div>

      <AddProviderModal
        open={showAddModal}
        providers={providers}
        onSelectPreset={openNewDraft}
        onSelectCustom={() => openNewDraft()}
        onClose={() => setShowAddModal(false)}
      />

      <ModelConfigDrawer
        open={Boolean(editingModel)}
        profileName={editingModel?.profileName ?? ''}
        model={editingModel?.model ?? null}
        busy={operation?.kind === 'save-model-options'}
        onClose={() => setEditingModel(null)}
        onSave={handleSaveModelOptions}
      />

      {deleteTarget && (
        <Modal
          title={`移除 ${deleteTarget.name || deleteTarget.savedName}？`}
          onClose={() => {
            if (operation?.kind !== 'remove-profile') {
              setDeleteTarget(null)
            }
          }}
          className="w-[460px]"
        >
          <div className="space-y-4">
            <p className="text-[13px] leading-relaxed text-text-secondary">
              这会永久删除该提供商配置（包含 Base URL、API Key
              与下属模型列表）。
            </p>
            {deleteTarget.savedName &&
              deleteTarget.savedName === configView?.activeProfile && (
                <p className="rounded-lg border border-warning/25 bg-warning-soft px-3 py-2 text-[12px] text-warning">
                  当前主模型正在使用此提供商，删除后将自动切换到其他可用配置。
                </p>
              )}
            <div className="flex justify-end gap-2 pt-1">
              <Button
                variant="secondary"
                disabled={operation?.kind === 'remove-profile'}
                onClick={() => setDeleteTarget(null)}
              >
                取消
              </Button>
              <Button
                variant="danger"
                disabled={operation?.kind === 'remove-profile'}
                onClick={() => void handleConfirmDelete()}
              >
                {operation?.kind === 'remove-profile'
                  ? '移除中...'
                  : '确认删除'}
              </Button>
            </div>
          </div>
        </Modal>
      )}
    </div>
  )
}
