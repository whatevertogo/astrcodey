import type { ThemePreference } from '../../lib/theme'
import { cn } from '../../lib/utils'
import { Button, Input } from '../ui'
import {
  type PendingOperation,
  type SettingsFeedback,
  settingsDividerClass,
  settingsPanelClass,
  settingsPrimaryButtonClass,
  settingsRowClass,
  THEME_OPTIONS,
} from './settingsSupport'

interface WorkspaceSettingsSectionProps {
  defaultWithoutProject: boolean
  defaultWorkspaceDirInput: string
  effectiveDefaultWorkspaceDir: string
  managedDefaultWorkspaceDir: string
  canBrowse: boolean
  operation: PendingOperation | null
  onChangeDefaultWithoutProject: (enabled: boolean) => void
  onChangeDefaultWorkspaceDir: (value: string) => void
  onSelectDirectory: () => void
  onSave: () => void
}

export function WorkspaceSettingsSection({
  defaultWithoutProject,
  defaultWorkspaceDirInput,
  effectiveDefaultWorkspaceDir,
  managedDefaultWorkspaceDir,
  canBrowse,
  operation,
  onChangeDefaultWithoutProject,
  onChangeDefaultWorkspaceDir,
  onSelectDirectory,
  onSave,
}: WorkspaceSettingsSectionProps) {
  const saving = operation?.kind === 'save-workspace'
  const hasCustomDir = defaultWorkspaceDirInput.trim().length > 0

  return (
    <div className="space-y-4">
      <div className={cn(settingsPanelClass, settingsDividerClass)}>
        <SettingsRadioOption
          name="newConversationMode"
          title="沿用当前或最近项目"
          hint="点击 New Conversation 时优先沿用当前/最近项目目录；尚无会话时提示选择，也可一键无项目开始"
          checked={!defaultWithoutProject}
          onSelect={() => onChangeDefaultWithoutProject(false)}
        />
        <SettingsRadioOption
          name="newConversationMode"
          title="默认无需项目直接开始"
          hint="点击 New Conversation 时直接创建无项目对话，不再要求先选择项目目录"
          checked={defaultWithoutProject}
          onSelect={() => onChangeDefaultWithoutProject(true)}
        />
      </div>

      <div className={cn(settingsPanelClass, 'space-y-3 p-4')}>
        <div>
          <label
            htmlFor="settings-default-workspace-dir"
            className="block text-[13px] font-medium text-text-primary"
          >
            默认工作目录（选填）
          </label>
          <p className="mt-0.5 text-[12px] text-text-muted">
            无项目对话下的工具和插件将在该目录内运行，对应会话归入侧边栏「Conversations」分组；留空则自动使用托管目录。
          </p>
        </div>

        <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
          <Input
            id="settings-default-workspace-dir"
            type="text"
            value={defaultWorkspaceDirInput}
            onChange={(event) =>
              onChangeDefaultWorkspaceDir(event.target.value)
            }
            placeholder={managedDefaultWorkspaceDir || '留空使用默认托管目录'}
            disabled={operation !== null}
            className="font-mono text-[12.5px]"
          />
          <div className="flex shrink-0 items-center gap-2">
            {canBrowse && (
              <Button
                variant="secondary"
                className="h-9 shrink-0 px-3 text-[12px]"
                disabled={operation !== null}
                onClick={onSelectDirectory}
              >
                选择目录
              </Button>
            )}
            {hasCustomDir && (
              <Button
                variant="secondary"
                className="h-9 shrink-0 px-3 text-[12px]"
                disabled={operation !== null}
                onClick={() => onChangeDefaultWorkspaceDir('')}
              >
                恢复默认
              </Button>
            )}
          </div>
        </div>

        {effectiveDefaultWorkspaceDir && (
          <div className="flex min-w-0 items-center gap-1.5 text-[12px] text-text-muted">
            <span className="shrink-0">当前生效目录：</span>
            <span
              className="truncate font-mono text-text-secondary"
              title={effectiveDefaultWorkspaceDir}
            >
              {effectiveDefaultWorkspaceDir}
            </span>
          </div>
        )}
      </div>

      <div className="flex flex-wrap justify-end gap-2.5">
        <button
          type="button"
          className={settingsPrimaryButtonClass}
          onClick={onSave}
          disabled={operation !== null}
        >
          {saving ? '保存中...' : '保存工作区设置'}
        </button>
      </div>
    </div>
  )
}

interface PermissionsSettingsSectionProps {
  yoloEnabled: boolean
  operation: PendingOperation | null
  onChange: (enabled: boolean) => void
  onSave: () => void
}

export function PermissionsSettingsSection({
  yoloEnabled,
  operation,
  onChange,
  onSave,
}: PermissionsSettingsSectionProps) {
  const saving = operation?.kind === 'save-permissions'

  return (
    <div className="space-y-4">
      <div className={cn(settingsPanelClass, settingsDividerClass)}>
        <SettingsRadioOption
          name="approvalMode"
          title="手动确认"
          hint="工具调用前请求批准"
          checked={!yoloEnabled}
          onSelect={() => onChange(false)}
        />
        <SettingsRadioOption
          name="approvalMode"
          title="完全访问"
          hint="自动批准工具调用"
          checked={yoloEnabled}
          onSelect={() => onChange(true)}
        />
      </div>
      <div className="flex flex-wrap justify-end gap-2.5">
        <button
          type="button"
          className={settingsPrimaryButtonClass}
          onClick={onSave}
          disabled={operation !== null}
        >
          {saving ? '保存中...' : '保存权限'}
        </button>
      </div>
    </div>
  )
}

interface SettingsRadioOptionProps {
  name: string
  title: string
  hint: string
  checked: boolean
  onSelect: () => void
}

function SettingsRadioOption({
  name,
  title,
  hint,
  checked,
  onSelect,
}: SettingsRadioOptionProps) {
  return (
    <label
      className={cn(
        settingsRowClass,
        'cursor-pointer transition-colors hover:bg-surface-muted',
        checked && 'bg-surface-muted/60'
      )}
    >
      <span className="min-w-0">
        <span className="block text-[13px] font-medium text-text-primary">
          {title}
        </span>
        <span className="mt-0.5 block text-[12px] text-text-muted">{hint}</span>
      </span>
      <input
        type="radio"
        name={name}
        checked={checked}
        onChange={onSelect}
        className="h-4 w-4 shrink-0 accent-accent-strong"
      />
    </label>
  )
}

interface AppearanceSettingsSectionProps {
  preference: ThemePreference
  onChange: (preference: ThemePreference) => void
}

export function AppearanceSettingsSection({
  preference,
  onChange,
}: AppearanceSettingsSectionProps) {
  return (
    <div className={cn(settingsPanelClass, settingsDividerClass)}>
      {THEME_OPTIONS.map((option) => (
        <label
          key={option.value}
          className="flex cursor-pointer items-center justify-between gap-4 px-4 py-3 transition-colors hover:bg-surface-muted"
        >
          <span className="min-w-0">
            <span className="block text-[13px] font-medium text-text-primary">
              {option.label}
            </span>
            <span className="mt-0.5 block text-[12px] text-text-muted">
              {option.hint}
            </span>
          </span>
          <input
            type="radio"
            name="theme"
            value={option.value}
            checked={preference === option.value}
            onChange={() => onChange(option.value)}
            className="h-4 w-4 shrink-0 accent-accent-strong"
          />
        </label>
      ))}
    </div>
  )
}

export function SettingsFeedbackView({
  feedback,
}: {
  feedback: SettingsFeedback | null
}) {
  if (!feedback) return null
  return (
    <div
      className={cn(
        'mt-4 rounded-lg border px-4 py-3 text-[13px]',
        feedback.kind === 'success'
          ? 'border-success/20 bg-success-soft text-success'
          : feedback.kind === 'warning'
            ? 'border-warning/25 bg-warning-soft text-warning'
            : 'border-danger/20 bg-danger-soft text-danger'
      )}
    >
      {feedback.message}
    </div>
  )
}
