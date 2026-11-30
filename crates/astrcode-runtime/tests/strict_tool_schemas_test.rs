use std::collections::BTreeMap;

use astrcode_ai::{StrictToolProvider, prepare_strict_tools};
use astrcode_core::tool::ToolOrigin;
use astrcode_extension_sdk::extension::Registrar;

#[test]
fn compiles_all_first_party_non_mcp_tool_schemas() {
    let mut definitions = Vec::new();
    let states = astrcode_bundled_extensions::bundled_extension_ids()
        .into_iter()
        .map(|id| (id.to_string(), true))
        .collect::<BTreeMap<_, _>>();
    for extension in astrcode_bundled_extensions::bundled_extensions(&states) {
        let manifest = extension.manifest();
        if manifest.id() == "astrcode-mcp" {
            continue;
        }
        let mut registrar = Registrar::new();
        extension.register(&mut registrar);
        let (_, registrations) = registrar
            .finish(manifest)
            .expect("bundled extension registrations should match its manifest");
        definitions.extend(
            registrations
                .tools()
                .iter()
                .map(|registration| registration.definition().clone()),
        );
    }

    let mut openai_definitions = definitions.clone();
    prepare_strict_tools(&mut openai_definitions, true, StrictToolProvider::OpenAi)
        .expect("all first-party schemas should compile for OpenAI");
    assert!(
        openai_definitions
            .iter()
            .all(|definition| definition.strict)
    );

    prepare_strict_tools(&mut definitions, true, StrictToolProvider::Anthropic)
        .expect("all first-party schemas should compile or deterministically degrade");
    let downgraded_bundled = definitions
        .iter()
        .filter(|definition| definition.origin == ToolOrigin::Bundled && !definition.strict)
        .map(|definition| definition.name.as_str())
        .collect::<Vec<_>>();
    assert!(
        !downgraded_bundled.is_empty(),
        "Anthropic's strict aggregate limits should downgrade overflow bundled tools"
    );
    for coding_tool in [
        "read",
        "read_tool_result",
        "write",
        "edit",
        "patch",
        "glob",
        "grep",
        "shell",
        "shell_poll",
    ] {
        assert!(
            definitions
                .iter()
                .any(|definition| definition.name == coding_tool && definition.strict),
            "bundled coding tool {coding_tool} should remain in the prioritized strict subset"
        );
    }
}
