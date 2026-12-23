import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import { getHostBridge } from '../../lib/hostBridge'
import {
  getStoredTheme,
  setTheme,
  subscribeTheme,
  type ThemePreference,
} from '../../lib/theme'
import { cn, errorMessage } from '../../lib/utils'
import * as api from '../../services/api'
import type { ConfigView, ProviderSpecView } from '../../services/types'
import { useAppStore } from '../../store/conversation'
import { PageHeader } from '../layout/PageHeader'
import { Button, Icon, IconButton } from '../ui'
import { ProviderWorkbench } from './provider/ProviderWorkbench'
import {
  AppearanceSettingsSection,
  PermissionsSettingsSection,
  SettingsFeedbackView,
  WorkspaceSettingsSection,
} from './SettingsPanels'
import {
  type PendingOperation,
  type SettingsFeedback,
  type SettingsSection,
  SETTINGS_NAV_ITEMS,
} from './settingsSupport'

export interface SettingsPageProps {
  isSidebarOpen: boolean
  onToggleSidebar: () => void
  onOpenPlugins: () => void
}

export type RunSettingsOperation = <T = void>(
  nextOperation: PendingOperation,
  task: () => Promise<T>,
  options?: {
    onError?: (error: unknown) => SettingsFeedback | null
    rethrow?: boolean
  }
) => Promise<T | undefined>

export default function SettingsPage({
  isSidebarOpen,
  onToggleSidebar,
  onOpenPlugins,
}: SettingsPageProps) {
  const bumpModelRefreshKey = useAppStore((state) => state.bumpModelRefreshKey)
  const configRefreshKey = useAppStore((state) => state.configRefreshKey)
  const setWorkspaceConfig = useAppStore((state) => state.setWorkspaceConfig)
  const refreshSessions = useAppStore((state) => state.refreshSessions)
  const bridge = useMemo(() => getHostBridge(), [])
  const lastConfigRefreshKeyRef = useRef(configRefreshKey)
  const configRequestSeqRef = useRef(0)
  const [section, setSection] = useState<SettingsSection>('providers')
  const [configView, setConfigView] = useState<ConfigView | null>(null)
  const [providerCatalog, setProviderCatalog] = useState<ProviderSpecView[]>([])
  const [yoloEnabled, setYoloEnabled] = useState(false)
  const [defaultWithoutProject, setDefaultWithoutProject] = useState(false)
  const [defaultWorkspaceDirInput, setDefaultWorkspaceDirInput] = useState('')
  const [themePreference, setThemePreference] =
    useState<ThemePreference>(getStoredTheme)
  const [loading, setLoading] = useState(true)
  const [operation, setOperation] = useState<PendingOperation | null>(null)
  const [feedback, setFeedback] = useState<SettingsFeedback | null>(null)

  const applyConfig = useCallback(
    (config: ConfigView) => {
      configRequestSeqRef.current += 1
      setConfigView(config)
      setYoloEnabled(config.approvalMode === 'yolo')
      setDefaultWithoutProject(config.workspace.defaultWithoutProject)
      setDefaultWorkspaceDirInput(
        config.workspace.configuredDefaultWorkspaceDir ?? ''
      )
      setWorkspaceConfig(config.workspace)
    },
    [setWorkspaceConfig]
  )

  useEffect(() => {
    let cancelled = false
    const requestSeq = ++configRequestSeqRef.current
    const loadSettings = async () => {
      const [configResult, catalogResult] = await Promise.allSettled([
        api.getConfig(),
        api.getProviderCatalog(),
      ])
      if (cancelled) return

      const errors: string[] = []
      if (configResult.status === 'fulfilled') {
        if (requestSeq === configRequestSeqRef.current) {
          applyConfig(configResult.value)
        }
      } else {
        errors.push(`加载配置失败：${String(configResult.reason)}`)
      }
      if (catalogResult.status === 'fulfilled') {
        setProviderCatalog(catalogResult.value.providers)
      } else {
        errors.push(`加载 Provider 列表失败：${String(catalogResult.reason)}`)
      }
      setFeedback(
        errors.length > 0 ? { kind: 'error', message: errors.join('\n') } : null
      )
      setLoading(false)
    }

    void loadSettings()
    return () => {
      cancelled = true
    }
  }, [applyConfig])

  useEffect(() => {
    if (configRefreshKey === lastConfigRefreshKeyRef.current) return
    lastConfigRefreshKeyRef.current = configRefreshKey
    let cancelled = false
    const requestSeq = ++configRequestSeqRef.current
    void api
      .getConfig()
      .then((nextConfig) => {
        if (cancelled || requestSeq !== configRequestSeqRef.current) return
        applyConfig(nextConfig)
      })
      .catch((error) => {
        console.error('Failed to refresh settings config:', error)
      })
    return () => {
      cancelled = true
    }
  }, [applyConfig, configRefreshKey])

  useEffect(() => {
    return subscribeTheme((preference) => {
      setThemePreference(preference)
    })
  }, [])

  const refreshConfig = useCallback(async () => {
    applyConfig(await api.getConfig())
  }, [applyConfig])

  const runOperation: RunSettingsOperation = useCallback(
    async <T,>(
      nextOperation: PendingOperation,
      task: () => Promise<T>,
      options?: {
        onError?: (error: unknown) => SettingsFeedback | null
        rethrow?: boolean
      }
    ): Promise<T | undefined> => {
      setOperation(nextOperation)
      setFeedback(null)
      try {
        return await task()
      } catch (error) {
        if (options?.rethrow) throw error
        const nextFeedback = options?.onError
          ? options.onError(error)
          : { kind: 'error' as const, message: errorMessage(error) }
        if (nextFeedback) setFeedback(nextFeedback)
        return undefined
      } finally {
        setOperation(null)
      }
    },
    []
  )

  const handleSavePermissions = useCallback(async () => {
    if (!configView) return
    await runOperation({ kind: 'save-permissions' }, async () => {
      const res = await api.updateActiveSelection(
        configView.activeProfile,
        configView.activeModel,
        yoloEnabled ? 'yolo' : 'manual'
      )
      const nextConfig = await api.getConfig()
      applyConfig(nextConfig)
      bumpModelRefreshKey()
      setFeedback(
        res.warning
          ? { kind: 'warning', message: res.warning }
          : { kind: 'success', message: '已保存权限设置' }
      )
    })
  }, [applyConfig, bumpModelRefreshKey, configView, runOperation, yoloEnabled])

  const handleSelectWorkspaceDir = useCallback(async () => {
    if (!bridge.canSelectDirectory) return
    try {
      const selected = await bridge.selectDirectory()
      if (selected) {
        setDefaultWorkspaceDirInput(selected)
        setFeedback(null)
      }
    } catch (error) {
      setFeedback({ kind: 'error', message: errorMessage(error) })
    }
  }, [bridge])

  const handleSaveWorkspace = useCallback(async () => {
    await runOperation({ kind: 'save-workspace' }, async () => {
      const trimmedDir = defaultWorkspaceDirInput.trim()
      const res = await api.updateWorkspaceConfig({
        defaultWithoutProject,
        defaultWorkspaceDir: trimmedDir || null,
      })
      const nextConfig = await api.getConfig()
      applyConfig(nextConfig)
      void refreshSessions()
      setFeedback(
        res.warning
          ? { kind: 'warning', message: res.warning }
          : { kind: 'success', message: '已保存工作区设置' }
      )
    })
  }, [
    applyConfig,
    defaultWithoutProject,
    defaultWorkspaceDirInput,
    refreshSessions,
    runOperation,
  ])

  const handleReload = useCallback(async (): Promise<boolean> => {
    const ok = await runOperation({ kind: 'reload' }, async () => {
      await api.reloadConfig()
      await refreshConfig()
      bumpModelRefreshKey()
      setFeedback({ kind: 'success', message: '已从磁盘重载' })
      return true
    })
    return Boolean(ok)
  }, [bumpModelRefreshKey, refreshConfig, runOperation])

  const handleThemeChange = useCallback((preference: ThemePreference) => {
    setThemePreference(preference)
    setTheme(preference)
  }, [])

  const activeSectionMeta =
    SETTINGS_NAV_ITEMS.find((item) => item.id === section) ??
    SETTINGS_NAV_ITEMS[0]

  let sectionContent: ReactNode
  if (loading) {
    sectionContent = (
      <div className="flex items-center gap-2 text-[13px] text-text-secondary">
        <span className="h-4 w-4 animate-spin rounded-full border-2 border-border border-t-text-secondary" />
        加载设置...
      </div>
    )
  } else if (section === 'providers') {
    sectionContent = (
      <ProviderWorkbench
        configView={configView}
        providers={providerCatalog}
        operation={operation}
        onRunOperation={runOperation}
        onSetFeedback={setFeedback}
        onRefreshConfig={refreshConfig}
        onReload={handleReload}
        onBumpModelRefreshKey={bumpModelRefreshKey}
      />
    )
  } else if (section === 'workspace') {
    sectionContent = (
      <WorkspaceSettingsSection
        defaultWithoutProject={defaultWithoutProject}
        defaultWorkspaceDirInput={defaultWorkspaceDirInput}
        effectiveDefaultWorkspaceDir={
          configView?.workspace.effectiveDefaultWorkspaceDir ?? ''
        }
        managedDefaultWorkspaceDir={
          configView?.workspace.managedDefaultWorkspaceDir ?? ''
        }
        canBrowse={bridge.canSelectDirectory}
        operation={operation}
        onChangeDefaultWithoutProject={(enabled) => {
          setDefaultWithoutProject(enabled)
          setFeedback(null)
        }}
        onChangeDefaultWorkspaceDir={(value) => {
          setDefaultWorkspaceDirInput(value)
          setFeedback(null)
        }}
        onSelectDirectory={() => void handleSelectWorkspaceDir()}
        onSave={() => void handleSaveWorkspace()}
      />
    )
  } else if (section === 'permissions') {
    sectionContent = (
      <PermissionsSettingsSection
        yoloEnabled={yoloEnabled}
        operation={operation}
        onChange={(enabled) => {
          setYoloEnabled(enabled)
          setFeedback(null)
        }}
        onSave={() => void handleSavePermissions()}
      />
    )
  } else {
    sectionContent = (
      <AppearanceSettingsSection
        preference={themePreference}
        onChange={handleThemeChange}
      />
    )
  }

  return (
    <div className="flex h-full min-h-0 min-w-0 flex-col overflow-hidden bg-panel-bg">
      <PageHeader>
        <div className="flex min-w-0 items-center gap-2">
          {!isSidebarOpen && (
            <IconButton
              icon="sidebar"
              label="展开侧边栏"
              onClick={onToggleSidebar}
              className="-ml-1"
            />
          )}
          <Icon name="settings" size={18} className="text-text-muted" />
          <span className="truncate text-[14px] font-semibold text-text-primary">
            设置
          </span>
        </div>
        <div className="ml-auto">
          <Button
            variant="ghost"
            className="h-9 px-3 text-[13px]"
            onClick={onOpenPlugins}
          >
            插件
          </Button>
        </div>
      </PageHeader>

      <main className="min-h-0 flex-1 overflow-y-auto px-[var(--layout-page-padding-x)] py-7">
        <div className="mx-auto grid w-full max-w-[1160px] gap-7 lg:grid-cols-[176px_minmax(0,1fr)]">
          <SettingsNavigation
            section={section}
            onChange={(nextSection) => {
              setSection(nextSection)
              setFeedback(null)
            }}
          />
          <section className="min-w-0">
            <div className="mb-4 flex min-w-0 items-start justify-between gap-4">
              <div className="min-w-0">
                <h2 className="flex items-center gap-2 text-[18px] font-semibold leading-tight text-text-primary">
                  <Icon
                    name={activeSectionMeta.icon}
                    size={17}
                    className="text-text-muted"
                  />
                  {activeSectionMeta.label}
                </h2>
                <p className="mt-1 text-[13px] text-text-muted">
                  {activeSectionMeta.hint}
                </p>
              </div>
              <div className="hidden min-w-0 max-w-[360px] rounded-md border border-border bg-surface-soft px-2.5 py-1.5 text-right font-mono text-[12px] text-text-muted lg:block">
                <span className="block truncate">
                  {configView?.configPath ?? ''}
                </span>
              </div>
            </div>
            {configView?.warning && (
              <div
                role="status"
                className="mb-4 rounded-lg border border-warning/25 bg-warning-soft px-4 py-3 text-[13px] text-warning"
              >
                {configView.warning}
              </div>
            )}
            {sectionContent}
            <SettingsFeedbackView feedback={feedback} />
          </section>
        </div>
      </main>
    </div>
  )
}

function SettingsNavigation({
  section,
  onChange,
}: {
  section: SettingsSection
  onChange: (section: SettingsSection) => void
}) {
  return (
    <aside className="min-w-0">
      <div className="sticky top-0">
        <h1 className="px-2 text-[20px] font-semibold leading-tight text-text-primary">
          设置
        </h1>
        <nav className="mt-5 space-y-0.5">
          {SETTINGS_NAV_ITEMS.map((item) => (
            <button
              key={item.id}
              type="button"
              className="group block w-full text-left"
              onClick={() => onChange(item.id)}
            >
              <span
                className={cn(
                  'flex min-h-10 w-full items-center gap-2.5 rounded-md px-2.5 transition-colors',
                  section === item.id
                    ? 'text-text-primary'
                    : 'text-text-secondary group-hover:text-text-primary'
                )}
              >
                <span
                  className="h-1.5 w-1.5 shrink-0 rounded-full"
                  style={{
                    backgroundColor:
                      section === item.id
                        ? 'var(--accent-strong)'
                        : 'transparent',
                  }}
                />
                <Icon
                  name={item.icon}
                  size={15}
                  className="shrink-0 text-current"
                />
                <span className="min-w-0 truncate text-[13px] font-medium">
                  {item.label}
                </span>
              </span>
            </button>
          ))}
        </nav>
      </div>
    </aside>
  )
}
