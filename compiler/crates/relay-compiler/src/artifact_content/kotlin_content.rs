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
//!   (`Foo_Data`, `Foo_Variables`, `Foo_Key`, enums, input objects)
//! - an artifact object named after the definition carrying the runtime
//!   node as strict JSON (`nodeJson`) plus the source `hash`
//!
//! The node JSON is the same reader/normalization AST the JS artifact
//! embeds as an object literal, rendered by
//! `relay_codegen::Printer::print_*_json`. The Kotlin runtime parses it
//! once at startup; JS-only primitives appear as explicit marker objects
//! (`__graphqlModule`, `__jsModule`, ...) documented in relay-codegen.
//!
//! Naming: operation/fragment objects keep the definition name (matching
//! jetpack-compose-relay's adapter output). Split operations, updatable
//! queries, preloadable parameters, and the resolvers schema get suffixed
//! object names (`<Name>Operation`, `<Name>Updatable`, `<Name>Parameters`,
//! `RelayResolversSchema`) because their type exports already use the
//! plain definition name.

use std::fmt::Error as FmtError;
use std::fmt::Write;
use std::sync::Arc;

use graphql_ir::FragmentDefinition;
use graphql_ir::FragmentDefinitionName;
use graphql_ir::OperationDefinition;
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
use crate::config::Config;
use crate::config::ProjectConfig;

fn kotlin_header(
    config: &Config,
    project_config: &ProjectConfig,
    artifact_name: intern::string_key::StringKey,
    extra_annotations: Vec<String>,
) -> Result<ContentSections, FmtError> {
    let mut sections = ContentSections::default();
    sections.push(ContentSection::Docblock(generate_docblock_section(
        config,
        project_config,
        extra_annotations,
        artifact_name,
    )?));
    let mut section = GenericSection::default();
    if let Some(package) = &project_config.typegen_config.kotlin_package {
        writeln!(section, "package {package}")?;
        writeln!(section)?;
    }
    writeln!(section, "import io.relaykotlin.runtime.query.FragmentRef")?;
    writeln!(section, "import io.relaykotlin.runtime.query.RelayResult")?;
    sections.push(ContentSection::Generic(section));
    Ok(sections)
}

/// Embed JSON in a Kotlin raw string, escaping template starts.
fn kotlin_raw_string(json: &str) -> String {
    let escaped = json.replace('$', "${'$'}").replace("\"\"\"", "\"\"${'\"'}");
    format!("\"\"\"{escaped}\"\"\"")
}

fn node_object_section(
    object_name: &str,
    source_hash: Option<&str>,
    node_json: &str,
) -> Result<GenericSection, FmtError> {
    let mut section = GenericSection::default();
    writeln!(section, "public object {object_name} {{")?;
    if let Some(hash) = source_hash {
        writeln!(section, "    public const val hash: String = \"{hash}\"")?;
    }
    writeln!(
        section,
        "    public val nodeJson: String = {}",
        kotlin_raw_string(node_json)
    )?;
    writeln!(section, "}}")?;
    Ok(section)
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
    let mut sections = kotlin_header(
        config,
        project_config,
        normalization_operation.name.item.0,
        extra_annotations,
    )?;
    if !skip_types {
        let maybe_provided_variables =
            printer.print_provided_variables(schema, normalization_operation);
        let mut section = GenericSection::default();
        write!(
            section,
            "{}",
            generate_operation_type_exports_section(
                typegen_operation,
                normalization_operation,
                schema,
                project_config,
                fragment_locations,
                maybe_provided_variables,
            )
        )?;
        sections.push(ContentSection::Generic(section));
    }
    let node_json = printer.print_request_json(
        schema,
        normalization_operation,
        &operation_fragment,
        request_parameters,
    );
    sections.push(ContentSection::Generic(node_object_section(
        normalization_operation.name.item.0.lookup(),
        Some(source_hash),
        &node_json,
    )?));
    sections.into_signed_bytes()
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
) -> Result<Vec<u8>, FmtError> {
    let mut sections = kotlin_header(config, project_config, reader_fragment.name.item.0, vec![])?;
    if !skip_types {
        let mut section = GenericSection::default();
        write!(
            section,
            "{}",
            generate_fragment_type_exports_section(
                typegen_fragment,
                schema,
                project_config,
                fragment_locations,
            )
        )?;
        sections.push(ContentSection::Generic(section));
    }
    let node_json = printer.print_fragment_json(schema, reader_fragment);
    sections.push(ContentSection::Generic(node_object_section(
        reader_fragment.name.item.0.lookup(),
        source_hash.map(|s| s.as_str()),
        &node_json,
    )?));
    sections.into_signed_bytes()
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
    let mut sections = kotlin_header(
        config,
        project_config,
        normalization_operation.name.item.0,
        vec![],
    )?;
    if let Some(typegen_operation) = typegen_operation {
        let mut section = GenericSection::default();
        write!(
            section,
            "{}",
            generate_split_operation_type_exports_section(
                typegen_operation,
                normalization_operation,
                schema,
                project_config,
                fragment_locations,
                no_optional_fields_in_raw_response_type,
            )
        )?;
        sections.push(ContentSection::Generic(section));
    }
    let node_json = printer.print_operation_json(schema, normalization_operation);
    let object_name = format!("{}Operation", normalization_operation.name.item.0.lookup());
    sections.push(ContentSection::Generic(node_object_section(
        &object_name,
        source_hash.map(|s| s.as_str()),
        &node_json,
    )?));
    sections.into_signed_bytes()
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
) -> Result<Vec<u8>, FmtError> {
    let operation_fragment = FragmentDefinition {
        name: reader_operation.name.map(|x| FragmentDefinitionName(x.0)),
        variable_definitions: reader_operation.variable_definitions.clone(),
        selections: reader_operation.selections.clone(),
        used_global_variables: Default::default(),
        directives: reader_operation.directives.clone(),
        type_condition: reader_operation.type_,
    };
    let mut sections = kotlin_header(config, project_config, reader_operation.name.item.0, vec![])?;
    if !skip_types {
        let mut section = GenericSection::default();
        write!(
            section,
            "{}",
            generate_operation_type_exports_section(
                typegen_operation,
                reader_operation,
                schema,
                project_config,
                fragment_locations,
                None,
            )
        )?;
        sections.push(ContentSection::Generic(section));
    }
    let node_json = printer.print_updatable_query_json(schema, &operation_fragment);
    let object_name = format!("{}Updatable", reader_operation.name.item.0.lookup());
    sections.push(ContentSection::Generic(node_object_section(
        &object_name,
        Some(source_hash),
        &node_json,
    )?));
    sections.into_signed_bytes()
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
    let mut sections = kotlin_header(
        config,
        project_config,
        normalization_operation.name.item.0,
        extra_annotations,
    )?;
    let node_json =
        printer.print_preloadable_request_json(schema, request_parameters, normalization_operation);
    let object_name = format!("{}Parameters", normalization_operation.name.item.0.lookup());
    sections.push(ContentSection::Generic(node_object_section(
        &object_name,
        None,
        &node_json,
    )?));
    sections.into_signed_bytes()
}

pub fn generate_kotlin_resolvers_schema(
    config: &Config,
    project_config: &ProjectConfig,
    printer: &mut Printer<'_>,
    schema: &SDLSchema,
) -> Result<Vec<u8>, FmtError> {
    let mut sections = kotlin_header(
        config,
        project_config,
        intern::string_key::StringKey::from(project_config.name),
        vec![],
    )?;
    let node_json = printer.print_resolvers_schema_json(schema);
    sections.push(ContentSection::Generic(node_object_section(
        "RelayResolversSchema",
        None,
        &node_json,
    )?));
    sections.into_signed_bytes()
}

pub fn generate_kotlin_schema_types(
    config: &Config,
    project_config: &ProjectConfig,
    schema: &SDLSchema,
    fragment_locations: &FragmentLocations,
) -> Result<Vec<u8>, FmtError> {
    let mut sections = kotlin_header(
        config,
        project_config,
        intern::string_key::StringKey::from(project_config.name),
        vec![],
    )?;
    let mut section = GenericSection::default();
    write!(
        section,
        "{}",
        generate_kotlin_schema_types_section(schema, project_config, fragment_locations)
    )?;
    sections.push(ContentSection::Generic(section));
    sections.into_signed_bytes()
}
