import { useCallback, useEffect, useState, type ReactNode } from 'react'
import {
  getStoredTheme,
  setTheme,
  subscribeTheme,
  type ThemePreference,
} from '../../lib/theme'
import { cn } from '../../lib/utils'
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
  WebSearchSettingsSection,
} from './SettingsPanels'
import {
  DEFAULT_WEB_SEARCH_FORM,
  webSearchFormFromConfig,
  webSearchFormToRequest,
  type PendingOperation,
  type SettingsFeedback,
  type SettingsSection,
  type WebSearchFormValue,
  SETTINGS_NAV_ITEMS,
} from './settingsSupport'

interface SettingsPageProps {
  isSidebarOpen: boolean
  onToggleSidebar: () => void
  onOpenPlugins: () => void
}

export default function SettingsPage({
  isSidebarOpen,
  onToggleSidebar,
  onOpenPlugins,
}: SettingsPageProps) {
  const bumpModelRefreshKey = useAppStore((state) => state.bumpModelRefreshKey)
  const [section, setSection] = useState<SettingsSection>('providers')
  const [configView, setConfigView] = useState<ConfigView | null>(null)
  const [providerCatalog, setProviderCatalog] = useState<ProviderSpecView[]>([])
  const [webSearchForm, setWebSearchForm] = useState<WebSearchFormValue>(
    DEFAULT_WEB_SEARCH_FORM
  )
  const [yoloEnabled, setYoloEnabled] = useState(false)
  const [themePreference, setThemePreference] =
    useState<ThemePreference>(getStoredTheme)
  const [loading, setLoading] = useState(true)
  const [operation, setOperation] = useState<PendingOperation | null>(null)
  const [feedback, setFeedback] = useState<SettingsFeedback | null>(null)

  const applyConfig = useCallback((config: ConfigView) => {
    setConfigView(config)
    setWebSearchForm(webSearchFormFromConfig(config.webSearch))
    setYoloEnabled(config.approvalMode === 'yolo')
  }, [])

  useEffect(() => {
    let cancelled = false
    const loadSettings = async () => {
      const [configResult, catalogResult] = await Promise.allSettled([
        api.getConfig(),
        api.getProviderCatalog(),
      ])
      if (cancelled) return

      const errors: string[] = []
      if (configResult.status === 'fulfilled') {
        applyConfig(configResult.value)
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
    return subscribeTheme((preference) => {
      setThemePreference(preference)
    })
  }, [])

  const refreshConfig = useCallback(async () => {
    applyConfig(await api.getConfig())
  }, [applyConfig])

  const runOperation = useCallback(
    async (
      nextOperation: PendingOperation,
      task: () => Promise<void>,
      errorFeedback?: (error: unknown) => SettingsFeedback
    ) => {
      setOperation(nextOperation)
      setFeedback(null)
      try {
        await task()
      } catch (error) {
        setFeedback(
          errorFeedback?.(error) ?? {
            kind: 'error',
            message: String(error),
          }
        )
      } finally {
        setOperation(null)
      }
    },
    []
  )

  const handleSavePermissions = useCallback(() => {
    if (!configView) return
    return runOperation({ kind: 'save-permissions' }, async () => {
      await api.updateActiveSelection(
        configView.activeProfile,
        configView.activeModel,
        configView.activeSmallProfile ?? undefined,
        configView.activeSmallModel ?? undefined,
        yoloEnabled ? 'yolo' : 'manual'
      )
      const nextConfig = await api.getConfig()
      applyConfig(nextConfig)
      bumpModelRefreshKey()
      setFeedback({ kind: 'success', message: '已保存权限设置' })
    })
  }, [applyConfig, bumpModelRefreshKey, configView, runOperation, yoloEnabled])

  const handleWebSearchFormChange = useCallback(
    (patch: Partial<WebSearchFormValue>) => {
      setWebSearchForm((current) => ({ ...current, ...patch }))
      setFeedback(null)
    },
    []
  )

  const handleSaveWebSearch = useCallback(
    () =>
      runOperation({ kind: 'save-web-search' }, async () => {
        const response = await api.updateWebSearchConfig(
          webSearchFormToRequest(webSearchForm)
        )
        await refreshConfig()
        setFeedback({
          kind: 'success',
          message: response.warning
            ? `已保存网络搜索设置；${response.warning}`
            : '已保存网络搜索设置',
        })
      }),
    [refreshConfig, runOperation, webSearchForm]
  )

  const handleReload = useCallback(
    () =>
      runOperation({ kind: 'reload' }, async () => {
        await api.reloadConfig()
        await refreshConfig()
        bumpModelRefreshKey()
        setFeedback({ kind: 'success', message: '已从磁盘重载' })
      }),
    [bumpModelRefreshKey, refreshConfig, runOperation]
  )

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
        onSetOperation={setOperation}
        onSetFeedback={setFeedback}
        onRefreshConfig={refreshConfig}
        onReload={handleReload}
        onBumpModelRefreshKey={bumpModelRefreshKey}
      />
    )
  } else if (section === 'web-search') {
    sectionContent = (
      <WebSearchSettingsSection
        webSearchView={configView?.webSearch ?? null}
        form={webSearchForm}
        operation={operation}
        onChange={handleWebSearchFormChange}
        onReload={() => void handleReload()}
        onSave={() => void handleSaveWebSearch()}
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
        <div
          className={cn(
            'mx-auto grid w-full gap-7 lg:grid-cols-[176px_minmax(0,1fr)]',
            section === 'providers' ? 'max-w-[1220px]' : 'max-w-[1040px]'
          )}
        >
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
