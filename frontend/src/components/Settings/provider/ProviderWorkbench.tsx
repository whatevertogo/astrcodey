import { useCallback, useMemo, useState } from 'react'
import { cn } from '../../../lib/utils'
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
  onSetOperation: (op: PendingOperation | null) => void
  onSetFeedback: (feedback: SettingsFeedback | null) => void
  onRefreshConfig: () => Promise<void>
  onReload: () => Promise<void>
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
  onSetOperation,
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

  const effectiveSelectedKey = useMemo(() => {
    if (selectedKey && sources.some((item) => item.key === selectedKey)) {
      return selectedKey
    }
    if (configView?.activeProfile) {
      const activeKey = profileKey(configView.activeProfile)
      if (sources.some((item) => item.key === activeKey)) {
        return activeKey
      }
    }
    return sources[0]?.key ?? null
  }, [configView?.activeProfile, selectedKey, sources])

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
      onSetOperation({ kind: 'save-profile', profileName: cleanName })
      onSetFeedback(null)
      try {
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
        setSelectedKey(nextKey)
        onSetFeedback({
          kind: res.warning ? 'error' : 'success',
          message: res.warning ?? `已保存提供商 ${res.profileName}`,
        })
        return res.profileName
      } catch (err) {
        onSetFeedback({
          kind: 'error',
          message: err instanceof Error ? err.message : String(err),
        })
        return null
      } finally {
        onSetOperation(null)
      }
    },
    [onBumpModelRefreshKey, onRefreshConfig, onSetFeedback, onSetOperation]
  )

  const handleFetchModels = useCallback(async () => {
    if (!activeDraft) return
    let targetName = activeDraft.originalName ?? activeDraft.name.trim()
    if (activeDraftDirty || !activeDraft.originalName) {
      const savedName = await persistDraft(activeDraft)
      if (!savedName) return
      targetName = savedName
    }
    onSetOperation({ kind: 'fetch-models', profileName: targetName })
    onSetFeedback(null)
    try {
      const res = await api.fetchProfileModels(targetName)
      setRemoteModelsByProfile((prev) => ({
        ...prev,
        [targetName]: res.models,
      }))
      onSetFeedback({
        kind: 'success',
        message: `从 ${targetName} 获取到 ${res.models.length} 个可用模型`,
      })
    } catch (err) {
      onSetFeedback({
        kind: 'error',
        message: `获取模型列表失败：${err instanceof Error ? err.message : String(err)}`,
      })
    } finally {
      onSetOperation(null)
    }
  }, [
    activeDraft,
    activeDraftDirty,
    onSetFeedback,
    onSetOperation,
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
      onSetOperation({
        kind: 'activate-selection',
        profileName: selectedSavedProfile.name,
        modelId,
      })
      onSetFeedback(null)
      try {
        await api.updateActiveSelection(
          selectedSavedProfile.name,
          modelId,
          configView.activeSmallProfile ?? undefined,
          configView.activeSmallModel ?? undefined,
          configView.approvalMode
        )
        await onRefreshConfig()
        onBumpModelRefreshKey()
        onSetFeedback({
          kind: 'success',
          message: `已将 ${selectedSavedProfile.name} / ${modelId} 设为主模型`,
        })
      } catch (err) {
        onSetFeedback({
          kind: 'error',
          message: err instanceof Error ? err.message : String(err),
        })
      } finally {
        onSetOperation(null)
      }
    },
    [
      configView,
      onBumpModelRefreshKey,
      onRefreshConfig,
      onSetFeedback,
      onSetOperation,
      selectedSavedProfile,
    ]
  )

  const handleActivateSmall = useCallback(
    async (profileName: string, modelId: string) => {
      if (!configView) return
      onSetOperation({
        kind: 'activate-selection',
        profileName,
        modelId,
      })
      onSetFeedback(null)
      try {
        await api.updateActiveSelection(
          configView.activeProfile,
          configView.activeModel,
          profileName,
          modelId,
          configView.approvalMode
        )
        await onRefreshConfig()
        onBumpModelRefreshKey()
        onSetFeedback({
          kind: 'success',
          message: `已将 ${profileName} / ${modelId} 设为小模型`,
        })
      } catch (err) {
        onSetFeedback({
          kind: 'error',
          message: err instanceof Error ? err.message : String(err),
        })
      } finally {
        onSetOperation(null)
      }
    },
    [
      configView,
      onBumpModelRefreshKey,
      onRefreshConfig,
      onSetFeedback,
      onSetOperation,
    ]
  )

  const handleClearSmallModel = useCallback(async () => {
    if (!configView) return
    onSetOperation({
      kind: 'activate-selection',
      profileName: configView.activeProfile,
      modelId: configView.activeModel,
    })
    onSetFeedback(null)
    try {
      await api.updateActiveSelection(
        configView.activeProfile,
        configView.activeModel,
        undefined,
        undefined,
        configView.approvalMode,
        true
      )
      await onRefreshConfig()
      onBumpModelRefreshKey()
      onSetFeedback({ kind: 'success', message: '小模型已恢复为跟随主模型' })
    } catch (err) {
      onSetFeedback({
        kind: 'error',
        message: err instanceof Error ? err.message : String(err),
      })
    } finally {
      onSetOperation(null)
    }
  }, [
    configView,
    onBumpModelRefreshKey,
    onRefreshConfig,
    onSetFeedback,
    onSetOperation,
  ])

  const handleTestSpecificModel = useCallback(
    async (profileName: string, modelId: string) => {
      const key = `${profileName}:${modelId}`
      onSetOperation({ kind: 'test-model', profileName, modelId })
      onSetFeedback(null)
      try {
        const result = await api.testModel({ profileName, modelId })
        setTestResults((prev) => ({ ...prev, [key]: result }))
      } catch (err) {
        setTestResults((prev) => ({
          ...prev,
          [key]: {
            success: false,
            message: err instanceof Error ? err.message : String(err),
          },
        }))
      } finally {
        onSetOperation(null)
      }
    },
    [onSetFeedback, onSetOperation]
  )

  const handleSaveModelOptions = useCallback(
    async (request: UpdateModelOptionsRequest) => {
      onSetOperation({
        kind: 'save-model-options',
        profileName: request.profileName,
        modelId: request.modelId,
      })
      onSetFeedback(null)
      try {
        await api.updateModelOptions(request)
        await onRefreshConfig()
        onBumpModelRefreshKey()
        setEditingModel(null)
        onSetFeedback({
          kind: 'success',
          message: `已更新模型 ${request.modelId} 参数`,
        })
      } finally {
        onSetOperation(null)
      }
    },
    [onBumpModelRefreshKey, onRefreshConfig, onSetFeedback, onSetOperation]
  )

  const handleConfirmDelete = useCallback(async () => {
    if (!deleteTarget) return
    if (!deleteTarget.savedName) {
      setNewDraft(null)
      setDeleteTarget(null)
      return
    }
    const targetName = deleteTarget.savedName
    onSetOperation({ kind: 'remove-profile', profileName: targetName })
    onSetFeedback(null)
    try {
      const res = await api.removeProviderPreset(targetName)
      await onRefreshConfig()
      onBumpModelRefreshKey()
      setDirtyDrafts((prev) => {
        const next = { ...prev }
        delete next[profileKey(targetName)]
        return next
      })
      setDeleteTarget(null)
      onSetFeedback({
        kind: 'success',
        message: res.warning ?? `已移除提供商 ${res.removedProfileName}`,
      })
    } catch (err) {
      onSetFeedback({
        kind: 'error',
        message: err instanceof Error ? err.message : String(err),
      })
    } finally {
      onSetOperation(null)
    }
  }, [
    deleteTarget,
    onBumpModelRefreshKey,
    onRefreshConfig,
    onSetFeedback,
    onSetOperation,
  ])

  const openDraftFromPreset = useCallback(
    (spec: ProviderSpecView) => {
      const existingNames = profiles.map((p) => p.name)
      const uniqueName = deduplicateProfileName(spec.id, existingNames)
      const defaultEndpoint =
        spec.endpoints.find((ep) => ep.isDefault) ?? spec.endpoints[0]
      setNewDraft({
        key: DRAFT_KEY,
        name: uniqueName,
        providerKind: spec.providerKind,
        wireFormat: spec.wireFormat,
        authScheme: spec.authScheme,
        baseUrl: defaultEndpoint?.baseUrl ?? '',
        apiKey: '',
        clearApiKey: false,
        hasSavedApiKey: false,
        capabilities: {
          promptCacheKey: spec.capabilities.promptCacheKey,
          streamUsage: spec.capabilities.streamUsage,
          strictToolUse: spec.capabilities.strictToolUse,
        },
        models: spec.defaultModel ? [{ id: spec.defaultModel }] : [],
      })
      setSelectedKey(DRAFT_KEY)
      setShowAddModal(false)
      onSetFeedback(null)
    },
    [onSetFeedback, profiles]
  )

  const openCustomDraft = useCallback(() => {
    const existingNames = profiles.map((p) => p.name)
    const uniqueName = deduplicateProfileName('custom-openai', existingNames)
    setNewDraft({
      key: DRAFT_KEY,
      name: uniqueName,
      providerKind: 'openai-compatible',
      wireFormat: 'openai_chat_completions',
      authScheme: 'bearer',
      baseUrl: '',
      apiKey: '',
      clearApiKey: false,
      hasSavedApiKey: false,
      capabilities: {
        promptCacheKey: false,
        streamUsage: false,
        strictToolUse: false,
      },
      models: [],
    })
    setSelectedKey(DRAFT_KEY)
    setShowAddModal(false)
    onSetFeedback(null)
  }, [onSetFeedback, profiles])

  const currentSmallProfile = configView?.activeSmallProfile || null
  const currentSmallModel = configView?.activeSmallModel || null
  const hasExplicitSmall = Boolean(currentSmallProfile && currentSmallModel)
  const mainKey = configView
    ? `${configView.activeProfile}:${configView.activeModel}`
    : ''
  const smallKey = hasExplicitSmall
    ? `${currentSmallProfile}:${currentSmallModel}`
    : mainKey

  return (
    <div className="space-y-4">
      {/* 顶部当前主/小模型路由摘要条 */}
      <section className="grid grid-cols-1 gap-3 rounded-xl border border-border bg-surface p-4 shadow-soft md:grid-cols-[minmax(0,1fr)_minmax(0,1fr)_auto] md:items-center">
        <div className="min-w-0 rounded-lg border border-border bg-surface-soft px-3.5 py-2.5">
          <div className="flex items-center justify-between gap-2">
            <span className="text-[12px] font-medium text-text-muted">
              当前主模型
            </span>
            <Badge variant="success" dot>
              主对话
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
                {testingModelKey === mainKey ? '测试中...' : '测试'}
              </Button>
            )}
          </div>
        </div>

        <div className="min-w-0 rounded-lg border border-border bg-surface-soft px-3.5 py-2.5">
          <div className="flex items-center justify-between gap-2">
            <span className="text-[12px] font-medium text-text-muted">
              当前小模型（摘要/辅助）
            </span>
            <Badge variant={hasExplicitSmall ? 'accent' : 'neutral'}>
              {hasExplicitSmall ? '独立指定' : '跟随主模型'}
            </Badge>
          </div>
          <div className="mt-1 flex items-center justify-between gap-2">
            <span
              className={cn(
                'min-w-0 truncate text-[13px]',
                hasExplicitSmall || configView?.activeModel
                  ? 'font-mono font-semibold text-text-primary'
                  : 'font-medium text-text-muted'
              )}
            >
              {hasExplicitSmall
                ? `${currentSmallProfile} / ${currentSmallModel}`
                : configView?.activeModel
                  ? `${configView.activeProfile} / ${configView.activeModel}`
                  : '尚未配置'}
            </span>
            <div className="flex shrink-0 items-center gap-1">
              {hasExplicitSmall && currentSmallProfile && currentSmallModel && (
                <>
                  <Button
                    variant="ghost"
                    className="h-7 px-2 text-[12px]"
                    disabled={busy}
                    onClick={() =>
                      void handleTestSpecificModel(
                        currentSmallProfile,
                        currentSmallModel
                      )
                    }
                  >
                    {testingModelKey === smallKey ? '测试中...' : '测试'}
                  </Button>
                  <Button
                    variant="ghost"
                    className="h-7 px-2 text-[12px]"
                    disabled={busy}
                    onClick={() => void handleClearSmallModel()}
                  >
                    恢复跟随
                  </Button>
                </>
              )}
            </div>
          </div>
        </div>

        <div className="flex justify-end">
          <Button
            variant="secondary"
            className="inline-flex h-9 items-center gap-1.5 whitespace-nowrap px-3 text-[12px]"
            disabled={busy}
            onClick={() => void onReload()}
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
          activeSmallProfile={configView?.activeSmallProfile}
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
          activeSmallProfile={configView?.activeSmallProfile}
          activeSmallModel={configView?.activeSmallModel}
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
          onActivateSmall={(id) => {
            if (selectedSavedProfile) {
              void handleActivateSmall(selectedSavedProfile.name, id)
            }
          }}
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
        onSelectPreset={openDraftFromPreset}
        onSelectCustom={openCustomDraft}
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
