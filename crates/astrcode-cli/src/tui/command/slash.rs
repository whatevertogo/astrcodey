//! 斜杠命令模型与面板过滤。
//!
//! 定义了 TUI 中支持的斜杠命令（如 /new、/resume、/quit 等），
//! 提供命令规范、输入解析、面板过滤和帮助文本生成等功能。

use std::sync::LazyLock;

/// 斜杠命令的规范描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlashCommandSpec {
    /// 命令名称（不含斜杠前缀）
    pub(crate) name: String,
    /// 用法示例（含斜杠前缀和参数占位符）
    pub(crate) usage: String,
    /// 命令描述
    pub(crate) description: String,
    /// 是否需要额外参数
    pub(crate) needs_argument: bool,
}

/// 已解析的斜杠命令枚举。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlashCommand {
    /// 创建新会话
    New,
    /// 恢复指定 ID 的会话
    Resume(String),
    /// 切换当前会话或全局默认模型
    Model,
    /// 退出 astrcode
    Quit,
    /// 显示帮助信息
    Help,
    /// 插件注册的扩展命令
    Extension { name: String, arguments: String },
}

/// 内置斜杠命令规范列表（进程内只初始化一次）。
static BUILTIN_COMMANDS: LazyLock<Vec<SlashCommandSpec>> = LazyLock::new(|| {
    vec![
        SlashCommandSpec {
            name: "new".into(),
            usage: "/new".into(),
            description: "Create a fresh session".into(),
            needs_argument: false,
        },
        SlashCommandSpec {
            name: "resume".into(),
            usage: "/resume".into(),
            description: "Resume a previous session (interactive picker)".into(),
            needs_argument: false,
        },
        SlashCommandSpec {
            name: "model".into(),
            usage: "/model".into(),
            description: "Select the active AI model".into(),
            needs_argument: false,
        },
        SlashCommandSpec {
            name: "help".into(),
            usage: "/help".into(),
            description: "Show command help".into(),
            needs_argument: false,
        },
        SlashCommandSpec {
            name: "quit".into(),
            usage: "/quit".into(),
            description: "Exit astrcode".into(),
            needs_argument: false,
        },
    ]
});

/// 根据过滤字符串筛选匹配的斜杠命令。
///
/// 合并内置命令和扩展命令，去掉前导 `/` 后按前缀匹配。
/// 空过滤字符串返回全部命令。
pub(crate) fn filtered<'a>(
    filter: &str,
    extension_commands: &'a [SlashCommandSpec],
) -> Vec<&'a SlashCommandSpec> {
    let trimmed = filter.trim_start_matches('/').trim();
    let all = BUILTIN_COMMANDS.iter().chain(extension_commands.iter());

    if trimmed.is_empty() {
        return all.collect();
    }

    let filter = trimmed.to_ascii_lowercase();
    all.filter(|command| {
        command.name.starts_with(filter.as_str())
            || command
                .usage
                .trim_start_matches('/')
                .starts_with(filter.as_str())
    })
    .collect()
}

/// 尝试将输入字符串解析为斜杠命令。
///
/// 输入必须以 `/` 开头。支持命令别名（如 `/q` = `/quit`，`/ls` = `/sessions`）。
/// 未匹配内置命令时检查扩展命令名列表（大小写不敏感，与 server 端一致）。
/// 返回 `None` 表示输入不是斜杠命令。
pub(crate) fn parse(input: &str, extension_command_names: &[String]) -> Option<SlashCommand> {
    let input = input.trim();
    if !input.starts_with('/') {
        return None;
    }

    // 分离命令名和参数
    let (cmd, arg) = match input[1..].split_once(char::is_whitespace) {
        Some((c, a)) => (c, a.trim()),
        None => (&input[1..], ""),
    };
    let cmd = astrcode_core::command::normalize_slash_command_name(cmd);

    match cmd.as_str() {
        "new" => Some(SlashCommand::New),
        "resume" | "r" => Some(SlashCommand::Resume(arg.to_string())),
        "model" => Some(SlashCommand::Model),
        "quit" | "q" | "exit" => Some(SlashCommand::Quit),
        "help" | "?" => Some(SlashCommand::Help),
        _ => {
            if extension_command_names.iter().any(|name| name == &cmd) {
                Some(SlashCommand::Extension {
                    name: cmd,
                    arguments: arg.to_string(),
                })
            } else {
                None
            }
        },
    }
}

/// 根据命令规范生成输入框中应显示的命令行文本。
///
/// 需要参数的命令仅返回命令前缀加空格（等待用户输入参数），
/// 不需要参数的命令返回完整用法字符串。
pub(crate) fn command_line_for(spec: &SlashCommandSpec) -> String {
    if spec.needs_argument {
        let command = spec.usage.split_whitespace().next().unwrap_or(&spec.usage);
        format!("{command} ")
    } else {
        spec.usage.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_commands_by_prefix() {
        let commands = filtered("re", &[]);
        assert!(commands.iter().any(|command| command.name == "resume"));
    }

    #[test]
    fn parses_aliases() {
        assert_eq!(parse("/q", &[]), Some(SlashCommand::Quit));
    }
}
