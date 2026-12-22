/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Kotlin artifact content generation (fork-only language, used by
//! jetpack-compose-relay).
//!
//! A Kotlin artifact is a `.graphql.kt` file containing:
//! - the typegen types section rendered by the Kotlin printer
//!   (`Foo_Data`, `Foo_Variables`, `Foo_Key`, `Foo_Data_parse`, enums,
//!   input objects)
//! - an artifact object named after the definition carrying the runtime
//!   node as strict JSON (`nodeJson`) plus the source `hash`, and
//!   implementing the jetpack-compose-relay runtime contract:
//!   operations implement `RelayQuery<Foo_Data>` / `RelayMutation<...>`
//!   / `RelaySubscription<...>` with
//!   `override val request: ConcreteRequest by lazy {
//!   RelayArtifactJson.parseRequest(nodeJson) }` and `parseData`
//!   delegating to `Foo_Data_parse`; fragments implement
//!   `RelayFragment<Foo_Key, Foo_Data>` with
//!   `RelayArtifactJson.parseFragment(nodeJson)`.
//!
//! The node JSON is the same reader/normalization AST the JS artifact
//! embeds as an object literal, rendered by
//! `relay_codegen::Printer::print_*_json`. The Kotlin runtime parses it
//! once (lazily, on first `request`/`fragment` access); JS-only
//! primitives appear as explicit marker objects (`__graphqlModule`,
//! `__jsModule`, ...) documented in relay-codegen.
//!
//! Naming: operation/fragment objects keep the definition name (matching
//! jetpack-compose-relay's adapter output). Split operations, updatable
//! queries, preloadable parameters, and the resolvers schema get suffixed
//! object names (`<Name>Operation`, `<Name>Updatable`, `<Name>Parameters`,
//! `RelayResolversSchema`) because their type exports already use the
//! plain definition name. Those objects additionally carry a lazily
//! parsed accessor (`operation` / `fragment` / `parameters`) via the
//! matching `RelayArtifactJson` entry point; the resolvers schema
//! object carries `nodeJson` only (no runtime accessor yet).
//! `@refetchable` fragments implement `RelayRefetchableFragment` (or
//! `RelayPaginationFragment` when `@connection` metadata is present),
//! with `refetchQuery` referencing the generated refetch operation
//! object and `paginationMetadata` derived by the runtime parser from
//! the fragment metadata, exactly as the adapter's literal was.

use std::fmt::Error as FmtError;
use std::fmt::Write;
use std::sync::Arc;

use graphql_ir::FragmentDefinition;
use graphql_ir::FragmentDefinitionName;
use graphql_ir::OperationDefinition;
use graphql_ir::Program;
use graphql_syntax::OperationKind;
use intern::Lookup;
use relay_codegen::Printer;
use relay_codegen::QueryID;
use relay_codegen::build_request_params;
use relay_typegen::FragmentLocations;
use relay_typegen::generate_fragment_type_exports_section;
use relay_typegen::generate_kotlin_schema_types_section;
use relay_typegen::generate_operation_type_exports_section;
use relay_typegen::generate_split_operation_type_exports_section;
use schema::SDLSchema;

use super::content::generate_docblock_section;
use super::content_section::ContentSection;
use super::content_section::ContentSections;
use super::content_section::GenericSection;
use super::kotlin_resolvers::emit_kotlin_resolvers;
use crate::config::Config;
use crate::config::ProjectConfig;

/// Runtime types the generated body may reference, with their imports.
/// Imports are emitted only for tokens actually present in the body
/// (the `nodeJson` payload is excluded from the scan).
const RUNTIME_IMPORTS: &[(&str, &str)] = &[
    (
        "ConcreteRequest",
        "io.github.palindrom615.relay.runtime.query.ConcreteRequest",
    ),
    ("DataID", "io.github.palindrom615.relay.runtime.store.DataID"),
    (
        "FragmentRef",
        "io.github.palindrom615.relay.runtime.query.FragmentRef",
    ),
    (
        "ReaderFragment",
        "io.github.palindrom615.relay.runtime.query.ReaderFragment",
    ),
    (
        "RelayArtifactJson",
        "io.github.palindrom615.relay.runtime.query.RelayArtifactJson",
    ),
    (
        "RelayFragment",
        "io.github.palindrom615.relay.runtime.query.RelayFragment",
    ),
    (
        "RelayMutation",
        "io.github.palindrom615.relay.runtime.query.RelayMutation",
    ),
    (
        "RelayQuery",
        "io.github.palindrom615.relay.runtime.query.RelayQuery",
    ),
    (
        "RelayResult",
        "io.github.palindrom615.relay.runtime.query.RelayResult",
    ),
    (
        "RelaySubscription",
        "io.github.palindrom615.relay.runtime.query.RelaySubscription",
    ),
    (
        "RelayVariables",
        "io.github.palindrom615.relay.runtime.query.RelayVariables",
    ),
    (
        "NormalizationOperation",
        "io.github.palindrom615.relay.runtime.query.NormalizationOperation",
    ),
    (
        "PaginationMetadata",
        "io.github.palindrom615.relay.runtime.query.PaginationMetadata",
    ),
    (
        "PossibleTypesRegistry",
        "io.github.palindrom615.relay.runtime.query.PossibleTypesRegistry",
    ),
    (
        "RelayPaginationFragment",
        "io.github.palindrom615.relay.runtime.query.RelayPaginationFragment",
    ),
    (
        "RelayRefetchableFragment",
        "io.github.palindrom615.relay.runtime.query.RelayRefetchableFragment",
    ),
    (
        "RelayResolverRegistry",
        "io.github.palindrom615.relay.runtime.store.RelayResolverRegistry",
    ),
    (
        "RequestParameters",
        "io.github.palindrom615.relay.runtime.query.RequestParameters",
    ),
];

fn contains_token(body: &str, token: &str) -> bool {
    let bytes = body.as_bytes();
    let mut start = 0;
    while let Some(pos) = body[start..].find(token) {
        let pos = start + pos;
        let before_ok =
            pos == 0 || !(bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_');
        let end = pos + token.len();
        let after_ok =
            end >= bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if before_ok && after_ok {
            return true;
        }
        start = pos + token.len();
    }
    false
}

/// Assemble docblock + package/imports header + body sections. The
/// header imports are derived from `scan_body` (types section plus
/// artifact-object declaration/members, excluding the node JSON).
#[allow(clippy::too_many_arguments)]
fn assemble(
    config: &Config,
    project_config: &ProjectConfig,
    artifact_name: intern::string_key::StringKey,
    extra_annotations: Vec<String>,
    scan_body: &str,
    body_sections: Vec<String>,
) -> Result<Vec<u8>, FmtError> {
    let mut sections = ContentSections::default();
    sections.push(ContentSection::Docblock(generate_docblock_section(
        config,
        project_config,
        extra_annotations,
        artifact_name,
    )?));
    let mut header = GenericSection::default();
    if let Some(package) = &project_config.typegen_config.kotlin_package {
        writeln!(header, "package {package}")?;
        writeln!(header)?;
    }
    let mut wrote_import = false;
    for (token, import) in RUNTIME_IMPORTS {
        if contains_token(scan_body, token) {
            writeln!(header, "import {import}")?;
            wrote_import = true;
        }
    }
    if wrote_import {
        writeln!(header)?;
    }
    sections.push(ContentSection::Generic(header));
    for body in body_sections {
        let mut section = GenericSection::default();
        write!(section, "{body}")?;
        sections.push(ContentSection::Generic(section));
    }
    sections.into_signed_bytes()
}

/// Embed JSON in a Kotlin raw string, escaping template starts.
fn kotlin_raw_string(json: &str) -> String {
    let escaped = json.replace('$', "${'$'}").replace("\"\"\"", "\"\"${'\"'}");
    format!("\"\"\"{escaped}\"\"\"")
}

/// Artifact object: `hash` + `nodeJson`, plus an optional runtime
/// contract supertype and members (parsed request/fragment accessor
/// and `parseData`). Returns (full section, scan text without JSON).
fn node_object_section(
    object_name: &str,
    source_hash: Option<&str>,
    node_json: &str,
    supertype: Option<&str>,
    members: &[String],
) -> (String, String) {
    let supertype_suffix = match supertype {
        Some(supertype) => format!(" : {supertype}"),
        None => String::new(),
    };
    let mut scan = format!("public object {object_name}{supertype_suffix} {{\n");
    if source_hash.is_some() {
        scan.push_str("    public const val hash: String\n");
    }
    scan.push_str("    public val nodeJson: String\n");
    for member in members {
        scan.push_str(member);
        scan.push('\n');
    }
    scan.push_str("}\n");

    let mut section = format!("public object {object_name}{supertype_suffix} {{\n");
    if let Some(hash) = source_hash {
        section.push_str(&format!("    public const val hash: String = \"{hash}\"\n"));
    }
    section.push_str(&format!(
        "    public val nodeJson: String = {}\n",
        kotlin_raw_string(node_json)
    ));
    for member in members {
        section.push_str(member);
        section.push('\n');
    }
    section.push_str("}\n");
    (section, scan)
}

#[allow(clippy::too_many_arguments)]
pub fn generate_kotlin_operation(
    config: &Config,
    project_config: &ProjectConfig,
    printer: &mut Printer<'_>,
    schema: &SDLSchema,
    normalization_operation: &OperationDefinition,
    reader_operation: &OperationDefinition,
    typegen_operation: &OperationDefinition,
    source_hash: &str,
    text: &Option<String>,
    id_and_text_hash: &Option<QueryID>,
    skip_types: bool,
    fragment_locations: &FragmentLocations,
    reader_program: Option<&Program>,
) -> Result<Vec<u8>, FmtError> {
    let mut request_parameters = build_request_params(normalization_operation);
    if id_and_text_hash.is_some() {
        request_parameters.id = id_and_text_hash;
        if project_config
            .persist
            .as_ref()
            .is_some_and(|config| config.include_query_text())
        {
            request_parameters.text.clone_from(text);
        }
    } else {
        request_parameters.text.clone_from(text);
    }
    let operation_fragment = FragmentDefinition {
        name: reader_operation.name.map(|x| FragmentDefinitionName(x.0)),
        variable_definitions: reader_operation.variable_definitions.clone(),
        selections: reader_operation.selections.clone(),
        used_global_variables: Default::default(),
        directives: reader_operation.directives.clone(),
        type_condition: reader_operation.type_,
    };
    let extra_annotations = match id_and_text_hash {
        Some(QueryID::Persisted { text_hash, .. }) => vec![format!("@relayHash {text_hash}")],
        _ => vec![],
    };
    let types = if skip_types {
        String::new()
    } else {
        let maybe_provided_variables =
            printer.print_provided_variables(schema, normalization_operation);
        generate_operation_type_exports_section(
            typegen_operation,
            normalization_operation,
            schema,
            project_config,
            fragment_locations,
            maybe_provided_variables,
        )
    };
    let node_json = printer.print_request_json(
        schema,
        normalization_operation,
        &operation_fragment,
        request_parameters,
    );
    let name = normalization_operation.name.item.0.lookup();
    let contract = match normalization_operation.kind {
        OperationKind::Query => "RelayQuery",
        OperationKind::Mutation => "RelayMutation",
        OperationKind::Subscription => "RelaySubscription",
    };
    let resolver_emit = emit_kotlin_resolvers(
        name,
        &reader_operation.selections,
        reader_operation.type_,
        schema,
        project_config,
        reader_program,
    );
    let mut members = vec![
        "    public override val request: ConcreteRequest by lazy { RelayArtifactJson.parseRequest(nodeJson) }".to_string(),
        format!(
            "    public override fun parseData(raw: Map<String, Any?>): {name}_Data = {name}_Data_parse(raw)"
        ),
    ];
    members.extend(resolver_emit.register_helpers);
    let (object, object_scan) = node_object_section(
        name,
        Some(source_hash),
        &node_json,
        Some(&format!("{contract}<{name}_Data>")),
        &members,
    );
    let scan = format!("{types}{}{object_scan}", resolver_emit.data_classes);
    let mut sections = vec![types];
    if !resolver_emit.data_classes.is_empty() {
        sections.push(resolver_emit.data_classes);
    }
    sections.push(object);
    assemble(
        config,
        project_config,
        normalization_operation.name.item.0,
        extra_annotations,
        &scan,
        sections,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn generate_kotlin_fragment(
    config: &Config,
    project_config: &ProjectConfig,
    printer: &mut Printer<'_>,
    schema: &SDLSchema,
    reader_fragment: &FragmentDefinition,
    typegen_fragment: &FragmentDefinition,
    source_hash: Option<&String>,
    skip_types: bool,
    fragment_locations: &FragmentLocations,
    reader_program: Option<&Program>,
) -> Result<Vec<u8>, FmtError> {
    let types = if skip_types {
        String::new()
    } else {
        generate_fragment_type_exports_section(
            typegen_fragment,
            schema,
            project_config,
            fragment_locations,
        )
    };
    let node_json = printer.print_fragment_json(schema, reader_fragment);
    let name = reader_fragment.name.item.0.lookup();
    let refetchable = relay_transforms::RefetchableMetadata::find(&reader_fragment.directives);
    let has_connection =
        relay_transforms::extract_connection_metadata_from_directive(&reader_fragment.directives)
            .is_some_and(|metadata| !metadata.is_empty());
    let (contract, mut members) = match &refetchable {
        Some(metadata) if has_connection => (
            format!("RelayPaginationFragment<{name}_Key, {name}_Data>"),
            vec![
                format!(
                    "    public override val refetchQuery: RelayQuery<*> = {}",
                    metadata.operation_name.0.lookup()
                ),
                "    public override val paginationMetadata: PaginationMetadata by lazy { RelayArtifactJson.parseFragmentArtifact(nodeJson).refetchMetadata!!.pagination!! }".to_string(),
            ],
        ),
        Some(metadata) => (
            format!("RelayRefetchableFragment<{name}_Key, {name}_Data>"),
            vec![format!(
                "    public override val refetchQuery: RelayQuery<*> = {}",
                metadata.operation_name.0.lookup()
            )],
        ),
        None => (format!("RelayFragment<{name}_Key, {name}_Data>"), Vec::new()),
    };
    members.push(
        "    public override val fragment: ReaderFragment by lazy { RelayArtifactJson.parseFragment(nodeJson) }".to_string(),
    );
    members.push(format!(
        "    public override fun parseData(raw: Map<String, Any?>): {name}_Data = {name}_Data_parse(raw)"
    ));
    let resolver_emit = emit_kotlin_resolvers(
        name,
        &reader_fragment.selections,
        reader_fragment.type_condition,
        schema,
        project_config,
        reader_program,
    );
    members.extend(resolver_emit.register_helpers);
    let (object, object_scan) = node_object_section(
        name,
        source_hash.map(|s| s.as_str()),
        &node_json,
        Some(&contract),
        &members,
    );
    let scan = format!("{types}{}{object_scan}", resolver_emit.data_classes);
    let mut sections = vec![types];
    if !resolver_emit.data_classes.is_empty() {
        sections.push(resolver_emit.data_classes);
    }
    sections.push(object);
    assemble(
        config,
        project_config,
        reader_fragment.name.item.0,
        vec![],
        &scan,
        sections,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn generate_kotlin_split_operation(
    config: &Config,
    project_config: &ProjectConfig,
    printer: &mut Printer<'_>,
    schema: &SDLSchema,
    normalization_operation: &OperationDefinition,
    typegen_operation: &Option<Arc<OperationDefinition>>,
    source_hash: Option<&String>,
    fragment_locations: &FragmentLocations,
    no_optional_fields_in_raw_response_type: bool,
) -> Result<Vec<u8>, FmtError> {
    let types = match typegen_operation {
        Some(typegen_operation) => generate_split_operation_type_exports_section(
            typegen_operation,
            normalization_operation,
            schema,
            project_config,
            fragment_locations,
            no_optional_fields_in_raw_response_type,
        ),
        None => String::new(),
    };
    let node_json = printer.print_operation_json(schema, normalization_operation);
    let raw_name = normalization_operation.name.item.0.lookup();
    let sanitized = raw_name
        .replace("$normalization", "_Normalization")
        .replace('$', "_");
    let object_name = format!("{sanitized}Operation");
    let (object, object_scan) = node_object_section(
        &object_name,
        source_hash.map(|s| s.as_str()),
        &node_json,
        None,
        &["    public val operation: NormalizationOperation by lazy { RelayArtifactJson.parseSplitOperation(nodeJson) }".to_string()],
    );
    let scan = format!("{types}{object_scan}");
    assemble(
        config,
        project_config,
        normalization_operation.name.item.0,
        vec![],
        &scan,
        vec![types, object],
    )
}

#[allow(clippy::too_many_arguments)]
pub fn generate_kotlin_updatable_query(
    config: &Config,
    project_config: &ProjectConfig,
    printer: &mut Printer<'_>,
    schema: &SDLSchema,
    reader_operation: &OperationDefinition,
    typegen_operation: &OperationDefinition,
    source_hash: &str,
    skip_types: bool,
    fragment_locations: &FragmentLocations,
    reader_program: Option<&Program>,
) -> Result<Vec<u8>, FmtError> {
    let operation_fragment = FragmentDefinition {
        name: reader_operation.name.map(|x| FragmentDefinitionName(x.0)),
        variable_definitions: reader_operation.variable_definitions.clone(),
        selections: reader_operation.selections.clone(),
        used_global_variables: Default::default(),
        directives: reader_operation.directives.clone(),
        type_condition: reader_operation.type_,
    };
    let types = if skip_types {
        String::new()
    } else {
        generate_operation_type_exports_section(
            typegen_operation,
            reader_operation,
            schema,
            project_config,
            fragment_locations,
            None,
        )
    };
    let node_json = printer.print_updatable_query_json(schema, &operation_fragment);
    let base_name = reader_operation.name.item.0.lookup();
    let object_name = format!("{base_name}Updatable");
    let resolver_emit = emit_kotlin_resolvers(
        base_name,
        &reader_operation.selections,
        reader_operation.type_,
        schema,
        project_config,
        reader_program,
    );
    let mut members = vec![
        "    public val fragment: ReaderFragment by lazy { RelayArtifactJson.parseUpdatableQuery(nodeJson) }".to_string(),
    ];
    members.extend(resolver_emit.register_helpers);
    let (object, object_scan) = node_object_section(
        &object_name,
        Some(source_hash),
        &node_json,
        None,
        &members,
    );
    let scan = format!("{types}{}{object_scan}", resolver_emit.data_classes);
    let mut sections = vec![types];
    if !resolver_emit.data_classes.is_empty() {
        sections.push(resolver_emit.data_classes);
    }
    sections.push(object);
    assemble(
        config,
        project_config,
        reader_operation.name.item.0,
        vec![],
        &scan,
        sections,
    )
}

pub fn generate_kotlin_preloadable_query_parameters(
    config: &Config,
    project_config: &ProjectConfig,
    printer: &mut Printer<'_>,
    schema: &SDLSchema,
    normalization_operation: &OperationDefinition,
    query_id: &QueryID,
) -> Result<Vec<u8>, FmtError> {
    let mut request_parameters = build_request_params(normalization_operation);
    let cloned_query_id = Some(query_id.clone());
    request_parameters.id = &cloned_query_id;
    let extra_annotations = match query_id {
        QueryID::Persisted { text_hash, .. } => vec![format!("@relayHash {text_hash}")],
        _ => vec![],
    };
    let node_json =
        printer.print_preloadable_request_json(schema, request_parameters, normalization_operation);
    let object_name = format!("{}Parameters", normalization_operation.name.item.0.lookup());
    let (object, object_scan) = node_object_section(
        &object_name,
        None,
        &node_json,
        None,
        &["    public val parameters: RequestParameters by lazy { RelayArtifactJson.parsePreloadableParameters(nodeJson) }".to_string()],
    );
    assemble(
        config,
        project_config,
        normalization_operation.name.item.0,
        extra_annotations,
        &object_scan,
        vec![object],
    )
}

pub fn generate_kotlin_resolvers_schema(
    config: &Config,
    project_config: &ProjectConfig,
    printer: &mut Printer<'_>,
    schema: &SDLSchema,
) -> Result<Vec<u8>, FmtError> {
    let node_json = printer.print_resolvers_schema_json(schema);
    let (object, object_scan) =
        node_object_section("RelayResolversSchema", None, &node_json, None, &[]);
    assemble(
        config,
        project_config,
        intern::string_key::StringKey::from(project_config.name),
        vec![],
        &object_scan,
        vec![object],
    )
}

pub fn generate_kotlin_schema_types(
    config: &Config,
    project_config: &ProjectConfig,
    schema: &SDLSchema,
    fragment_locations: &FragmentLocations,
) -> Result<Vec<u8>, FmtError> {
    let types = generate_kotlin_schema_types_section(schema, project_config, fragment_locations);
    assemble(
        config,
        project_config,
        intern::string_key::StringKey::from(project_config.name),
        vec![],
        &types.clone(),
        vec![types],
    )
}
