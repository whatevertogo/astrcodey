mod persistent;
mod shell;

use std::sync::{Arc, atomic::AtomicU64};

use astrcode_extension_sdk::{
    builder::ExtensionToolDefinition,
    extension::{
        HookMode, HookResult, LifecycleContext, LifecycleEvent, LifecycleHandler, Registrar,
    },
    tool::{ToolPromptMetadata, ToolPromptTag},
};

pub(super) fn register(registrar: &mut Registrar, default_shell_timeout_secs: Arc<AtomicU64>) {
    let persistent_pool = Arc::new(persistent::PersistentShellPool::default());
    let system_prompt = || ToolPromptMetadata::new(String::new()).prompt_tag(ToolPromptTag::System);
    registrar.tool(
        ExtensionToolDefinition::from_definition(shell::definition()).with_prompt(system_prompt()),
        Arc::new(shell::ShellHandler::new(Arc::clone(
            &default_shell_timeout_secs,
        ))),
    );
    registrar.tool(
        ExtensionToolDefinition::from_definition(shell::poll_definition())
            .with_prompt(system_prompt()),
        Arc::new(shell::ShellPollHandler::default()),
    );
    registrar.tool(
        ExtensionToolDefinition::from_definition(persistent::session_definition())
            .with_prompt(system_prompt()),
        Arc::new(persistent::ShellSessionHandler::new(
            default_shell_timeout_secs,
            Arc::clone(&persistent_pool),
        )),
    );
    registrar.on_lifecycle(
        LifecycleEvent::SessionShutdown,
        HookMode::Advisory,
        0,
        Arc::new(PersistentShellCleanupHandler { persistent_pool }),
    );
}

struct PersistentShellCleanupHandler {
    persistent_pool: Arc<persistent::PersistentShellPool>,
}

#[async_trait::async_trait]
impl LifecycleHandler for PersistentShellCleanupHandler {
    async fn handle(
        &self,
        ctx: LifecycleContext,
    ) -> Result<HookResult, astrcode_extension_sdk::extension::ExtensionError> {
        self.persistent_pool
            .forget_owner_session(ctx.session_id().as_str());
        Ok(HookResult::Allow)
    }
}
