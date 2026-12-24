//! Catalog of Host Capabilities implemented by App Core.
//!
//! This module owns each stable identity, its actual implementation version,
//! and its first dispatch boundary. Capability-specific behavior remains in the
//! owning adapter modules; callers should use the lookup functions here.

use std::collections::BTreeMap;

use semver::Version;

pub(super) const PLUGIN_STORAGE_CAPABILITY: &str = "storage.plugin";
pub(super) const SEMANTIC_STORAGE: &str = "storage.semantic";
pub(super) const SEMANTIC_SNAPSHOT_CAPABILITY: &str = "semantic.snapshot";
pub(super) const NEURAL_CHUNK_TEXT_CAPABILITY: &str = "neural.chunk_text";
pub(super) const NEURAL_EMBED_CAPABILITY: &str = "neural.embed";
pub(super) const PLUGIN_INVOKE_CAPABILITY: &str = "plugin.invoke";
pub(super) const CONNECTOR_REQUEST_CAPABILITY: &str = "runtime.connector_request";
pub(super) const FRONTEND_ACTION: &str = "frontend.action";
pub(super) const FRONTEND_CANVAS: &str = "frontend.canvas";
pub(super) const NEURAL_LLM: &str = "neural.llm";
pub(super) const NEURAL_DECISIONS: &str = "neural.decisions";
pub(super) const SPEECH_TO_TEXT: &str = "modalities.speech_to_text";
pub(super) const TEXT_TO_SPEECH: &str = "modalities.text_to_speech";
pub(super) const BACKGROUND_JOB: &str = "runtime.background_job";
pub(super) const TURN_WAIT: &str = "runtime.turn_wait";
pub(super) const PROJECT_EXECUTION: &str = "runtime.project_execution";
pub(super) const SCOPED_MCP: &str = "runtime.scoped_mcp";
pub(super) const EXCLUSIVE_LANE: &str = "runtime.exclusive_lane";
pub(super) const ASSISTANT_ENGINE_AVAILABILITY: &str = "runtime.assistant_engine_availability";
/// Reports whether the speech dependencies a voice session needs are installed,
/// so a missing selection is startup-detectable instead of only surfacing
/// mid-turn (issue #92).
pub(super) const SPEECH_AVAILABILITY: &str = "runtime.speech_availability";
pub(super) const DOCUMENT_CONVERSION_OPTIONS: &str = "runtime.document_conversion_options";
pub(super) const INDEX_PUBLICATION: &str = "project.index";
pub(super) const PROJECT_IMPORT: &str = "project.import";
/// Routes a call to a service the embedding product installed by name; a
/// product that installs none leaves every extension unavailable.
pub(super) const HOST_EXTENSION: &str = "host.extension";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HostCapabilityRoute {
    PluginStorage,
    SemanticStorage,
    SemanticSnapshot,
    ProjectSource,
    IndexPublication,
    ProjectImport,
    NeuralEmbed,
    NeuralChunkText,
    PluginInvokeAuthorization,
    KnowledgeAuthority,
    ConnectorRequest,
    Services,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct HostCapabilityDefinition {
    pub(super) id: &'static str,
    pub(super) route: HostCapabilityRoute,
    major: u64,
    minor: u64,
    patch: u64,
}

impl HostCapabilityDefinition {
    pub(super) fn version(&self) -> Version {
        Version::new(self.major, self.minor, self.patch)
    }
}

const HOST_CAPABILITIES: [HostCapabilityDefinition; 27] = [
    HostCapabilityDefinition {
        minor: 5,
        ..capability(
            super::knowledge_authority::CAPABILITY,
            HostCapabilityRoute::KnowledgeAuthority,
        )
    },
    capability(
        PLUGIN_STORAGE_CAPABILITY,
        HostCapabilityRoute::PluginStorage,
    ),
    semantic_capability(),
    capability("project.source", HostCapabilityRoute::ProjectSource),
    HostCapabilityDefinition {
        minor: 1,
        ..capability(INDEX_PUBLICATION, HostCapabilityRoute::IndexPublication)
    },
    capability(PROJECT_IMPORT, HostCapabilityRoute::ProjectImport),
    capability(
        SEMANTIC_SNAPSHOT_CAPABILITY,
        HostCapabilityRoute::SemanticSnapshot,
    ),
    capability(NEURAL_EMBED_CAPABILITY, HostCapabilityRoute::NeuralEmbed),
    capability(
        NEURAL_CHUNK_TEXT_CAPABILITY,
        HostCapabilityRoute::NeuralChunkText,
    ),
    capability(
        PLUGIN_INVOKE_CAPABILITY,
        HostCapabilityRoute::PluginInvokeAuthorization,
    ),
    HostCapabilityDefinition {
        minor: 1,
        ..capability(
            CONNECTOR_REQUEST_CAPABILITY,
            HostCapabilityRoute::ConnectorRequest,
        )
    },
    capability(FRONTEND_ACTION, HostCapabilityRoute::Services),
    capability(FRONTEND_CANVAS, HostCapabilityRoute::Services),
    capability(NEURAL_LLM, HostCapabilityRoute::Services),
    capability(NEURAL_DECISIONS, HostCapabilityRoute::Services),
    capability(SPEECH_TO_TEXT, HostCapabilityRoute::Services),
    capability(TEXT_TO_SPEECH, HostCapabilityRoute::Services),
    capability(BACKGROUND_JOB, HostCapabilityRoute::Services),
    capability(TURN_WAIT, HostCapabilityRoute::Services),
    HostCapabilityDefinition {
        minor: 1,
        ..capability(PROJECT_EXECUTION, HostCapabilityRoute::Services)
    },
    capability(SCOPED_MCP, HostCapabilityRoute::Services),
    capability(EXCLUSIVE_LANE, HostCapabilityRoute::Services),
    capability(ASSISTANT_ENGINE_AVAILABILITY, HostCapabilityRoute::Services),
    capability(SPEECH_AVAILABILITY, HostCapabilityRoute::Services),
    capability(DOCUMENT_CONVERSION_OPTIONS, HostCapabilityRoute::Services),
    capability("runtime.audio_session", HostCapabilityRoute::Services),
    capability(HOST_EXTENSION, HostCapabilityRoute::Services),
];

const fn capability(id: &'static str, route: HostCapabilityRoute) -> HostCapabilityDefinition {
    HostCapabilityDefinition {
        id,
        route,
        major: 1,
        minor: 0,
        patch: 0,
    }
}

const fn semantic_capability() -> HostCapabilityDefinition {
    HostCapabilityDefinition {
        id: SEMANTIC_STORAGE,
        route: HostCapabilityRoute::SemanticStorage,
        major: 1,
        minor: 10,
        patch: 0,
    }
}

pub(super) fn host_capability_definition(id: &str) -> Option<&'static HostCapabilityDefinition> {
    HOST_CAPABILITIES
        .iter()
        .find(|definition| definition.id == id)
}

#[cfg(test)]
pub(super) fn host_capability_definitions() -> &'static [HostCapabilityDefinition] {
    &HOST_CAPABILITIES
}

/// Returns the actual versions implemented by App Core.
///
/// # Example
/// ```
/// let versions = lumvise_app_core::compiled_host_capability_versions();
/// assert_eq!(versions["neural.llm"], semver::Version::new(1, 0, 0));
/// ```
pub fn compiled_host_capability_versions() -> BTreeMap<&'static str, Version> {
    HOST_CAPABILITIES
        .iter()
        .map(|definition| (definition.id, definition.version()))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn catalog_contains_each_host_capability_once() {
        let identities = HOST_CAPABILITIES
            .iter()
            .map(|definition| definition.id)
            .collect::<BTreeSet<_>>();

        assert_eq!(identities.len(), 27);
        assert_eq!(identities, expected_identities());
    }

    #[test]
    fn catalog_publishes_actual_versions() {
        let versions = compiled_host_capability_versions();
        let manifests = bundled_manifests();
        assert!(!manifests.is_empty(), "no bundled plugin manifests found");
        for manifest in &manifests {
            assert_bundled_requirements(manifest, &versions);
        }
    }

    fn bundled_manifests() -> Vec<lumvise_plugin_package::PluginManifest> {
        let builtins = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugin/builtins");
        let mut paths: Vec<_> = std::fs::read_dir(&builtins)
            .unwrap_or_else(|error| panic!("{}: {error}", builtins.display()))
            .map(|entry| entry.unwrap().path().join("lumvise-plugin-manifest.json"))
            .filter(|path| path.is_file())
            .collect();
        paths.sort();
        paths
            .iter()
            .map(|path| serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap())
            .collect()
    }

    fn assert_bundled_requirements(
        manifest: &lumvise_plugin_package::PluginManifest,
        versions: &BTreeMap<&str, Version>,
    ) {
        let plugin = &manifest.plugin_id;
        for requirement in &manifest.host_capabilities {
            let id = &requirement.id;
            let version = versions
                .get(id.as_str())
                .unwrap_or_else(|| panic!("{plugin} requires missing host capability {id}"));
            let required = semver::VersionReq::parse(&requirement.version).unwrap();
            assert!(
                required.matches(version),
                "{plugin} requires {id} {required}, host publishes {version}"
            );
        }
    }

    #[test]
    fn lookup_returns_the_owned_dispatch_route() {
        for (id, route) in expected_routes() {
            assert_route(id, route);
        }
        assert!(host_capability_definition("missing.capability").is_none());
    }

    fn assert_route(id: &str, expected: HostCapabilityRoute) {
        let definition = host_capability_definition(id).expect("catalog capability");

        assert_eq!(definition.route, expected);
    }

    fn expected_identities() -> BTreeSet<&'static str> {
        expected_routes().into_iter().map(|(id, _)| id).collect()
    }

    fn expected_routes() -> [(&'static str, HostCapabilityRoute); 27] {
        [
            (
                super::super::knowledge_authority::CAPABILITY,
                HostCapabilityRoute::KnowledgeAuthority,
            ),
            (
                PLUGIN_STORAGE_CAPABILITY,
                HostCapabilityRoute::PluginStorage,
            ),
            (SEMANTIC_STORAGE, HostCapabilityRoute::SemanticStorage),
            ("project.source", HostCapabilityRoute::ProjectSource),
            (INDEX_PUBLICATION, HostCapabilityRoute::IndexPublication),
            (PROJECT_IMPORT, HostCapabilityRoute::ProjectImport),
            (
                SEMANTIC_SNAPSHOT_CAPABILITY,
                HostCapabilityRoute::SemanticSnapshot,
            ),
            (NEURAL_EMBED_CAPABILITY, HostCapabilityRoute::NeuralEmbed),
            (
                NEURAL_CHUNK_TEXT_CAPABILITY,
                HostCapabilityRoute::NeuralChunkText,
            ),
            (
                PLUGIN_INVOKE_CAPABILITY,
                HostCapabilityRoute::PluginInvokeAuthorization,
            ),
            (
                CONNECTOR_REQUEST_CAPABILITY,
                HostCapabilityRoute::ConnectorRequest,
            ),
            (FRONTEND_ACTION, HostCapabilityRoute::Services),
            (FRONTEND_CANVAS, HostCapabilityRoute::Services),
            (NEURAL_LLM, HostCapabilityRoute::Services),
            (NEURAL_DECISIONS, HostCapabilityRoute::Services),
            (SPEECH_TO_TEXT, HostCapabilityRoute::Services),
            (TEXT_TO_SPEECH, HostCapabilityRoute::Services),
            (BACKGROUND_JOB, HostCapabilityRoute::Services),
            (TURN_WAIT, HostCapabilityRoute::Services),
            (PROJECT_EXECUTION, HostCapabilityRoute::Services),
            (SCOPED_MCP, HostCapabilityRoute::Services),
            (EXCLUSIVE_LANE, HostCapabilityRoute::Services),
            (ASSISTANT_ENGINE_AVAILABILITY, HostCapabilityRoute::Services),
            (SPEECH_AVAILABILITY, HostCapabilityRoute::Services),
            (DOCUMENT_CONVERSION_OPTIONS, HostCapabilityRoute::Services),
            ("runtime.audio_session", HostCapabilityRoute::Services),
            (HOST_EXTENSION, HostCapabilityRoute::Services),
        ]
    }
}
