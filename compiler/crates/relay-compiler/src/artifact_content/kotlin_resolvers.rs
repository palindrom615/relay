/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Kotlin Relay Resolver model classes (`<Artifact>_<Type>_ResolverData`)
//! and typed `register<Field>Resolver` / `register<Type>ModelResolver`
//! helpers (fork-only, used by jetpack-compose-relay).
//!
//! Operates directly on the compiled reader IR + `SDLSchema` + `programs.reader`
//! fragment map so each artifact's `ResolverData` classes expose **only** the
//! fields actually selected in that artifact (including through fragment spreads
//! in model context), never the full schema type.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt::Write;

use graphql_ir::FragmentDefinitionName;
use graphql_ir::Program;
use graphql_ir::Selection;
use indexmap::IndexMap;
use indexmap::IndexSet;
use intern::Lookup;
use intern::string_key::Intern;
use intern::string_key::StringKey;
use relay_config::CustomType;
use relay_transforms::ClientEdgeMetadata;
use relay_transforms::ClientEdgeMetadataDirective;
use relay_transforms::RelayResolverMetadata;
use relay_transforms::ResolverOutputTypeInfo;
use schema::Field;
use schema::FieldID;
use schema::SDLSchema;
use schema::Schema;
use schema::Type;
use schema::TypeReference;

use crate::config::ProjectConfig;

const MODEL_INSTANCE_FIELD: &str = "__relay_model_instance";
const MODEL_INSTANCE_FRAGMENT_SUFFIX: &str = "____relay_model_instance";

const KOTLIN_KEYWORDS: &[&str] = &[
    "as", "break", "class", "continue", "do", "else", "false", "for", "fun", "if", "in",
    "interface", "is", "null", "object", "package", "return", "super", "this", "throw", "true",
    "try", "typealias", "typeof", "val", "var", "when", "while",
];

#[derive(Default, Debug)]
pub struct KotlinResolverEmit {
    /// Top-level `<Artifact>_<Type>_ResolverData` classes (with `fromMap`).
    pub data_classes: String,
    /// `register<Field>Resolver` / `register<Type>ModelResolver` members
    /// emitted inside the artifact object.
    pub register_helpers: Vec<String>,
}

#[derive(Default)]
struct ResolverDataShape {
    unbounded: bool,
    include_id: bool,
    selected: IndexSet<StringKey>,
    /// Fields selected unconditionally (not inside `@include`/`@skip` or a
    /// narrowing inline fragment). Any selected field NOT in this set is
    /// emitted as nullable so `fromMap` never throws when absent.
    unconditional: IndexSet<StringKey>,
    /// Selected fields from concrete inline fragments on an abstract type
    /// (`... on PhotoCard { imageUrl }`), stored with their schema types
    /// (emitted as nullable on the abstract `ResolverData`).
    concrete_fields: IndexMap<StringKey, TypeReference<Type>>,
}

impl ResolverDataShape {
    fn record_selected(&mut self, name: StringKey, in_condition: bool) {
        self.selected.insert(name);
        if !in_condition {
            self.unconditional.insert(name);
        }
    }
}

#[derive(Clone)]
struct FoundResolver {
    parent_type_name: StringKey,
    field_name: StringKey,
    field_id: Option<FieldID>,
    root_fragment: Option<StringKey>,
    is_client_edge_backing: bool,
    is_weak_client_edge_backing: bool,
    is_output_type_edge_backing: bool,
    is_model_resolver: bool,
}

pub fn emit_kotlin_resolvers(
    artifact_name: &str,
    selections: &[Selection],
    parent_type: Type,
    schema: &SDLSchema,
    project_config: &ProjectConfig,
    reader_program: Option<&Program>,
) -> KotlinResolverEmit {
    // Skip synthetic internal resolver fragments (`<Type>____relay_model_instance`, `<Type>__id`).
    if artifact_name.ends_with(MODEL_INSTANCE_FRAGMENT_SUFFIX) || artifact_name.ends_with("__id") {
        return KotlinResolverEmit::default();
    }

    let mut found = Vec::new();
    find_resolvers(selections, parent_type, schema, &mut found);
    if found.is_empty() {
        return KotlinResolverEmit::default();
    }

    let shapes = compute_resolver_data_shapes(
        selections,
        parent_type,
        &found,
        schema,
        reader_program,
    );

    let data_classes = emit_resolver_data_classes(
        artifact_name,
        &found,
        &shapes,
        schema,
        project_config,
    );
    let register_helpers = emit_register_helpers(
        artifact_name,
        &found,
        &shapes,
        schema,
        project_config,
    );

    KotlinResolverEmit {
        data_classes,
        register_helpers,
    }
}

fn find_resolvers(
    selections: &[Selection],
    parent_type: Type,
    schema: &SDLSchema,
    out: &mut Vec<FoundResolver>,
) {
    for selection in selections {
        match selection {
            Selection::ScalarField(scalar) => {
                if let Some(meta) = RelayResolverMetadata::find(&scalar.directives) {
                    push_resolver_from_metadata(meta, None, false, false, false, schema, out);
                }
            }
            Selection::FragmentSpread(spread) => {
                if let Some(meta) = RelayResolverMetadata::find(&spread.directives) {
                    push_resolver_from_metadata(
                        meta,
                        Some(spread.fragment.item.0),
                        false,
                        false,
                        false,
                        schema,
                        out,
                    );
                }
            }
            Selection::LinkedField(linked) => {
                let child_type = schema.field(linked.definition.item).type_.inner();
                find_resolvers(&linked.selections, child_type, schema, out);
            }
            Selection::InlineFragment(inline) => {
                if let Some(edge) = ClientEdgeMetadata::find(inline) {
                    let (backing_meta, backing_frag) = extract_backing_resolver(edge.backing_field);
                    let is_client_obj = matches!(
                        edge.metadata_directive,
                        ClientEdgeMetadataDirective::ClientObject { .. }
                    );
                    let has_model_resolvers = matches!(
                        edge.metadata_directive,
                        ClientEdgeMetadataDirective::ClientObject {
                            ref model_resolvers,
                            ..
                        } if !model_resolvers.is_empty()
                    );
                    let is_weak = is_client_obj
                        && !has_model_resolvers
                        && backing_meta.is_some_and(|m| {
                            matches!(
                                m.output_type_info,
                                ResolverOutputTypeInfo::Composite(ref info)
                                    if info.weak_object_instance_field.is_some()
                            )
                        });
                    let is_output_type = is_client_obj
                        && !has_model_resolvers
                        && backing_meta.is_some_and(|m| {
                            matches!(
                                m.output_type_info,
                                ResolverOutputTypeInfo::Composite(ref info)
                                    if info.weak_object_instance_field.is_none()
                            )
                        });
                    if let Some(meta) = backing_meta {
                        push_resolver_from_metadata(
                            meta,
                            backing_frag,
                            true,
                            is_weak,
                            is_output_type,
                            schema,
                            out,
                        );
                    }
                    if let ClientEdgeMetadataDirective::ClientObject {
                        ref model_resolvers,
                        ..
                    } = edge.metadata_directive
                    {
                        for mr in model_resolvers {
                            out.push(FoundResolver {
                                parent_type_name: mr.type_name.item.0,
                                field_name: MODEL_INSTANCE_FIELD.intern(),
                                field_id: Some(mr.model_field_id),
                                root_fragment: None,
                                is_client_edge_backing: false,
                                is_weak_client_edge_backing: false,
                                is_output_type_edge_backing: false,
                                is_model_resolver: true,
                            });
                        }
                    }
                    let child_type = schema.field(edge.linked_field.definition.item).type_.inner();
                    find_resolvers(&edge.linked_field.selections, child_type, schema, out);
                } else {
                    let next_type = inline.type_condition.unwrap_or(parent_type);
                    find_resolvers(&inline.selections, next_type, schema, out);
                }
            }
            Selection::Condition(cond) => {
                find_resolvers(&cond.selections, parent_type, schema, out);
            }
        }
    }
}

fn push_resolver_from_metadata(
    meta: &RelayResolverMetadata,
    root_fragment: Option<StringKey>,
    is_client_edge_backing: bool,
    is_weak_client_edge_backing: bool,
    is_output_type_edge_backing: bool,
    schema: &SDLSchema,
    out: &mut Vec<FoundResolver>,
) {
    let field_name = meta.field_name(schema);
    if field_name.lookup() == MODEL_INSTANCE_FIELD {
        return;
    }
    out.push(FoundResolver {
        parent_type_name: meta.field_parent_type_name(schema),
        field_name,
        field_id: Some(meta.field_id),
        root_fragment,
        is_client_edge_backing,
        is_weak_client_edge_backing,
        is_output_type_edge_backing,
        is_model_resolver: false,
    });
}

fn extract_backing_resolver(
    backing_field: &Selection,
) -> (Option<&RelayResolverMetadata>, Option<StringKey>) {
    match backing_field {
        Selection::FragmentSpread(spread) => (
            RelayResolverMetadata::find(&spread.directives),
            Some(spread.fragment.item.0),
        ),
        Selection::ScalarField(scalar) => (RelayResolverMetadata::find(&scalar.directives), None),
        _ => (None, None),
    }
}

fn compute_resolver_data_shapes(
    selections: &[Selection],
    parent_type: Type,
    found: &[FoundResolver],
    schema: &SDLSchema,
    reader_program: Option<&Program>,
) -> IndexMap<StringKey, ResolverDataShape> {
    let mut shapes: IndexMap<StringKey, ResolverDataShape> = IndexMap::new();
    let parent_name = schema.get_type_name(parent_type);

    // Fragment directly on a client type: its field resolvers receive the model
    // as dep, so root selections are model fields.
    let root_model_type = if found.iter().any(|r| {
        r.parent_type_name == parent_name
            && r.root_fragment
                .is_some_and(|f| f.lookup().ends_with(MODEL_INSTANCE_FRAGMENT_SUFFIX))
    }) {
        Some(parent_name)
    } else {
        None
    };

    let mut spread_path = HashSet::new();
    walk_shapes(
        selections,
        parent_type,
        root_model_type,
        false,
        false,
        schema,
        reader_program,
        &mut spread_path,
        &mut shapes,
    );
    shapes
}

#[allow(clippy::too_many_arguments)]
fn walk_shapes(
    selections: &[Selection],
    parent_type: Type,
    model_type: Option<StringKey>,
    in_output_type: bool,
    in_condition: bool,
    schema: &SDLSchema,
    reader_program: Option<&Program>,
    spread_path: &mut HashSet<FragmentDefinitionName>,
    shapes: &mut IndexMap<StringKey, ResolverDataShape>,
) {
    let parent_name = schema.get_type_name(parent_type);
    for selection in selections {
        match selection {
            Selection::ScalarField(scalar) => {
                let field = schema.field(scalar.definition.item);
                if let Some(mt) = model_type {
                    let shape = shapes.entry(mt).or_default();
                    shape.record_selected(field.name.item, in_condition);
                    if parent_name != mt {
                        shape
                            .concrete_fields
                            .entry(field.name.item)
                            .or_insert_with(|| make_nullable(&field.type_));
                    }
                }
            }
            Selection::FragmentSpread(spread) => {
                if let Some(meta) = RelayResolverMetadata::find(&spread.directives) {
                    let field = meta.field(schema);
                    let field_name = field.name.item;
                    if let Some(mt) = model_type {
                        let shape = shapes.entry(mt).or_default();
                        shape.record_selected(field_name, in_condition);
                        if parent_name != mt {
                            shape
                                .concrete_fields
                                .entry(field_name)
                                .or_insert_with(|| make_nullable(&field.type_));
                        }
                    }
                    if spread
                        .fragment
                        .item
                        .0
                        .lookup()
                        .ends_with(MODEL_INSTANCE_FRAGMENT_SUFFIX)
                    {
                        shapes.entry(parent_name).or_default();
                    }
                } else if let Some(mt) = model_type
                    && !spread_path.contains(&spread.fragment.item)
                {
                    if let Some(frag) = reader_program.and_then(|p| p.fragment(spread.fragment.item))
                    {
                        let narrows = schema.get_type_name(frag.type_condition) != mt;
                        spread_path.insert(spread.fragment.item);
                        walk_shapes(
                            &frag.selections,
                            frag.type_condition,
                            Some(mt),
                            in_output_type,
                            in_condition || narrows,
                            schema,
                            reader_program,
                            spread_path,
                            shapes,
                        );
                        spread_path.remove(&spread.fragment.item);
                    } else if reader_program.is_none() {
                        shapes.entry(mt).or_default().unbounded = true;
                    }
                }
            }
            Selection::LinkedField(linked) => {
                let field = schema.field(linked.definition.item);
                if let Some(mt) = model_type {
                    let shape = shapes.entry(mt).or_default();
                    shape.record_selected(field.name.item, in_condition);
                    if parent_name != mt {
                        shape
                            .concrete_fields
                            .entry(field.name.item)
                            .or_insert_with(|| make_nullable(&field.type_));
                    }
                }
                let child_type = field.type_.inner();
                // Inside any model context (weak, strong, or @outputType), a nested
                // linked object field carries ONLY its selected sub-fields.
                let next_model = if model_type.is_some() && is_resolver_object_type(child_type, schema) {
                    let child_name = schema.get_type_name(child_type);
                    shapes.entry(child_name).or_default();
                    Some(child_name)
                } else {
                    None
                };
                walk_shapes(
                    &linked.selections,
                    child_type,
                    next_model,
                    in_output_type && next_model.is_some(),
                    false,
                    schema,
                    reader_program,
                    spread_path,
                    shapes,
                );
            }
            Selection::InlineFragment(inline) => {
                if let Some(edge) = ClientEdgeMetadata::find(inline) {
                    let (backing_meta, _) = extract_backing_resolver(edge.backing_field);
                    if let (Some(mt), Some(meta)) = (model_type, backing_meta) {
                        let field = meta.field(schema);
                        let shape = shapes.entry(mt).or_default();
                        shape.record_selected(field.name.item, in_condition);
                        if parent_name != mt {
                            shape
                                .concrete_fields
                                .entry(field.name.item)
                                .or_insert_with(|| make_nullable(&field.type_));
                        }
                    }
                    let target_type = schema.field(edge.linked_field.definition.item).type_.inner();
                    let target_name = schema.get_type_name(target_type);
                    match &edge.metadata_directive {
                        ClientEdgeMetadataDirective::ClientObject {
                            model_resolvers, ..
                        } => {
                            let is_weak_or_output = model_resolvers.is_empty()
                                && backing_meta.is_some_and(|m| {
                                    matches!(
                                        m.output_type_info,
                                        ResolverOutputTypeInfo::Composite(_)
                                    )
                                });
                            let is_output_type = model_resolvers.is_empty()
                                && backing_meta.is_some_and(|m| {
                                    matches!(
                                        m.output_type_info,
                                        ResolverOutputTypeInfo::Composite(ref info)
                                            if info.weak_object_instance_field.is_none()
                                    )
                                });
                            let entry = shapes.entry(target_name).or_default();
                            if !is_weak_or_output {
                                entry.include_id = true;
                            }
                            walk_shapes(
                                &edge.linked_field.selections,
                                target_type,
                                Some(target_name),
                                is_output_type,
                                false,
                                schema,
                                reader_program,
                                spread_path,
                                shapes,
                            );
                        }
                        ClientEdgeMetadataDirective::ServerObject { .. } => {
                            let entry = shapes.entry(target_name).or_default();
                            entry.record_selected("id".intern(), false);
                            entry.include_id = true;
                            walk_shapes(
                                &edge.linked_field.selections,
                                target_type,
                                None,
                                false,
                                false,
                                schema,
                                reader_program,
                                spread_path,
                                shapes,
                            );
                        }
                    }
                } else {
                    let next_type = inline.type_condition.unwrap_or(parent_type);
                    let narrows = model_type.is_some_and(|mt| schema.get_type_name(next_type) != mt);
                    walk_shapes(
                        &inline.selections,
                        next_type,
                        model_type,
                        in_output_type,
                        in_condition || narrows,
                        schema,
                        reader_program,
                        spread_path,
                        shapes,
                    );
                }
            }
            Selection::Condition(cond) => {
                walk_shapes(
                    &cond.selections,
                    parent_type,
                    model_type,
                    in_output_type,
                    true,
                    schema,
                    reader_program,
                    spread_path,
                    shapes,
                );
            }
        }
    }
}

fn make_nullable(type_ref: &TypeReference<Type>) -> TypeReference<Type> {
    match type_ref {
        TypeReference::NonNull(inner) => inner.as_ref().clone(),
        other => other.clone(),
    }
}

fn emit_resolver_data_classes(
    artifact_name: &str,
    found: &[FoundResolver],
    shapes: &IndexMap<StringKey, ResolverDataShape>,
    schema: &SDLSchema,
    project_config: &ProjectConfig,
) -> String {
    let mut queue: VecDeque<StringKey> = VecDeque::new();
    for resolver in found {
        if let Some(field_id) = resolver.field_id {
            let ret_inner = schema.field(field_id).type_.inner();
            if is_resolver_object_type(ret_inner, schema) {
                queue.push_back(schema.get_type_name(ret_inner));
            }
        }
        let needs_parent = resolver.is_model_resolver
            || resolver
                .root_fragment
                .is_some_and(|f| f.lookup().ends_with(MODEL_INSTANCE_FRAGMENT_SUFFIX));
        if needs_parent
            && let Some(parent_type) = schema.get_type(resolver.parent_type_name)
            && is_resolver_object_type(parent_type, schema)
        {
            queue.push_back(resolver.parent_type_name);
        }
    }

    let mut visited: IndexSet<StringKey> = IndexSet::new();
    while let Some(type_name) = queue.pop_front() {
        if !visited.insert(type_name) {
            continue;
        }
        let shape = shapes.get(&type_name);
        for (_, field_type) in resolver_data_fields(type_name, schema, shape) {
            let inner = field_type.inner();
            if is_resolver_object_type(inner, schema) {
                let inner_name = schema.get_type_name(inner);
                if !visited.contains(&inner_name) {
                    queue.push_back(inner_name);
                }
            }
        }
    }

    let mut out = String::new();
    let compose_immutable = project_config.typegen_config.kotlin_compose_immutable;
    for type_name in visited {
        let class_name = resolver_data_class_name(artifact_name, type_name.lookup());
        let shape = shapes.get(&type_name);
        emit_resolver_data_class(
            &mut out,
            &class_name,
            type_name,
            artifact_name,
            schema,
            project_config,
            shape,
            compose_immutable,
        );
        out.push('\n');
    }
    out
}

fn resolver_data_fields(
    type_name: StringKey,
    schema: &SDLSchema,
    shape: Option<&ResolverDataShape>,
) -> Vec<(StringKey, TypeReference<Type>)> {
    let Some(type_) = schema.get_type(type_name) else {
        return Vec::new();
    };
    let field_ids: &[FieldID] = match type_ {
        Type::Object(id) => &schema.object(id).fields,
        Type::Interface(id) => &schema.interface(id).fields,
        _ => return Vec::new(),
    };
    // Never fall back to exposing the entire schema when shape is None:
    // only an explicit `unbounded = true` allows unselected schema fields.
    let selection_limited = !shape.is_some_and(|s| s.unbounded);
    let mut fields: Vec<(StringKey, TypeReference<Type>)> = Vec::new();
    let mut seen: HashSet<StringKey> = HashSet::new();
    let mut has_id = false;
    for &field_id in field_ids {
        let field = schema.field(field_id);
        let name = field.name.item;
        let name_str = name.lookup();
        if name_str == MODEL_INSTANCE_FIELD || name_str == "__typename" {
            continue;
        }
        if field_has_required_args(field) {
            continue;
        }
        if selection_limited {
            let allowed = shape.is_some_and(|s| {
                s.selected.contains(&name) || (s.include_id && name_str == "id")
            });
            if !allowed {
                continue;
            }
        }
        if name_str == "id" {
            has_id = true;
        }
        let is_conditional = shape.is_some_and(|s| {
            s.selected.contains(&name)
                && !s.unconditional.contains(&name)
                && !(s.include_id && name_str == "id")
        });
        let effective_type = if is_conditional {
            make_nullable(&field.type_)
        } else {
            field.type_.clone()
        };
        seen.insert(name);
        fields.push((name, effective_type));
    }
    if let Some(s) = shape {
        for (name, field_type) in &s.concrete_fields {
            if !seen.contains(name) {
                seen.insert(*name);
                fields.push((*name, field_type.clone()));
            }
        }
    }
    if shape.is_some_and(|s| s.include_id) && !has_id {
        let id_type = TypeReference::NonNull(Box::new(TypeReference::Named(
            schema.get_type("ID".intern()).unwrap_or(type_),
        )));
        fields.insert(0, ("id".intern(), id_type));
    }
    fields
}

fn field_has_required_args(field: &Field) -> bool {
    field
        .arguments
        .iter()
        .any(|arg| arg.type_.is_non_null() && arg.default_value.is_none())
}

#[allow(clippy::too_many_arguments)]
fn emit_resolver_data_class(
    out: &mut String,
    class_name: &str,
    type_name: StringKey,
    artifact_name: &str,
    schema: &SDLSchema,
    project_config: &ProjectConfig,
    shape: Option<&ResolverDataShape>,
    compose_immutable: bool,
) {
    let fields = resolver_data_fields(type_name, schema, shape);
    let is_abstract = schema
        .get_type(type_name)
        .is_some_and(|t| matches!(t, Type::Interface(_) | Type::Union(_)));
    let selection_limited = shape.is_some_and(|s| !s.unbounded);
    let has_typename = (is_abstract
        || shape.is_some_and(|s| s.selected.contains(&"__typename".intern())))
        && !fields.iter().any(|(n, _)| n.lookup() == "__typename");

    let _ = writeln!(
        out,
        "/** Typed Relay Resolver data for GraphQL type `{}`.{}{} */",
        type_name.lookup(),
        if selection_limited {
            " Limited to fields selected in this artifact."
        } else {
            ""
        },
        if is_abstract {
            " Abstract type: `__typename` + common fields only."
        } else {
            ""
        },
    );
    if compose_immutable {
        let _ = writeln!(out, "@androidx.compose.runtime.Immutable");
    }
    if fields.is_empty() {
        let mut props = Vec::new();
        let mut args = Vec::new();
        if has_typename {
            props.push("public val __typename: String? = null");
            args.push("__typename = raw[\"__typename\"] as? String");
        }
        props.push("public val raw: Map<String, Any?> = emptyMap()");
        args.push("raw = raw");
        let _ = writeln!(out, "public data class {class_name}({}) {{", props.join(", "));
        let _ = writeln!(out, "    public fun toMap(): Map<String, Any?> = raw");
        let _ = writeln!(out, "    public companion object {{");
        let _ = writeln!(
            out,
            "        public fun fromMap(raw: Map<String, Any?>): {class_name} = {class_name}({})",
            args.join(", ")
        );
        let _ = writeln!(out, "    }}");
        let _ = writeln!(out, "}}");
        return;
    }

    let _ = writeln!(out, "public data class {class_name}(");
    if has_typename {
        let _ = writeln!(out, "    public val __typename: String? = null,");
    }
    for (field_name, field_type) in &fields {
        let kt_type = kotlin_type_for_type_ref(field_type, schema, project_config, artifact_name);
        let default_val = if kt_type.ends_with('?') {
            " = null"
        } else if matches!(
            field_type,
            TypeReference::List(_) | TypeReference::NonNull(_) if field_type.is_list()
        ) {
            " = emptyList()"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "    public val {}: {kt_type}{default_val},",
            kotlin_ident(field_name.lookup())
        );
    }
    let _ = writeln!(out, ") {{");
    let _ = writeln!(out, "    public fun toMap(): Map<String, Any?> = buildMap {{");
    if has_typename {
        let _ = writeln!(out, "        __typename?.let {{ put(\"__typename\", it) }}");
    }
    for (field_name, field_type) in &fields {
        let ident = kotlin_ident(field_name.lookup());
        let wire = quote_kotlin(field_name.lookup());
        let val_expr = to_map_expr(&ident, field_type, schema, 0);
        let _ = writeln!(out, "        put({wire}, {val_expr})");
    }
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "    public companion object {{");
    let _ = writeln!(out, "        @Suppress(\"UNCHECKED_CAST\")");
    let _ = writeln!(
        out,
        "        public fun fromMap(raw: Map<String, Any?>): {class_name} = {class_name}("
    );
    if has_typename {
        let _ = writeln!(out, "            __typename = raw[\"__typename\"] as? String,");
    }
    for (field_name, field_type) in &fields {
        let ident = kotlin_ident(field_name.lookup());
        let access = format!("raw[{}]", quote_kotlin(field_name.lookup()));
        let expr = parse_type_ref_expr(
            &access,
            field_type,
            schema,
            project_config,
            artifact_name,
            field_name.lookup(),
            0,
        );
        let _ = writeln!(out, "            {ident} = {expr},");
    }
    let _ = writeln!(out, "        )");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}");
}

fn emit_register_helpers(
    artifact_name: &str,
    found: &[FoundResolver],
    shapes: &IndexMap<StringKey, ResolverDataShape>,
    schema: &SDLSchema,
    project_config: &ProjectConfig,
) -> Vec<String> {
    let mut distinct: Vec<&FoundResolver> = Vec::new();
    let mut seen: HashSet<(StringKey, StringKey, bool)> = HashSet::new();
    for r in found {
        if seen.insert((r.parent_type_name, r.field_name, r.is_model_resolver)) {
            distinct.push(r);
        }
    }

    let mut name_counts: HashMap<StringKey, usize> = HashMap::new();
    for r in &distinct {
        if !r.is_model_resolver {
            *name_counts.entry(r.field_name).or_insert(0) += 1;
        }
    }

    let mut used_names: HashSet<String> = HashSet::new();
    let mut unique_name = |base: String| -> String {
        let mut candidate = base.clone();
        let mut n = 2usize;
        while !used_names.insert(candidate.clone()) {
            candidate = format!("{base}_{n}");
            n += 1;
        }
        candidate
    };

    let mut out = Vec::new();
    for r in distinct {
        let parent = r.parent_type_name.lookup();
        if r.is_model_resolver {
            let model_type = if schema
                .get_type(r.parent_type_name)
                .is_some_and(|t| is_resolver_object_type(t, schema))
            {
                resolver_data_class_name(artifact_name, parent)
            } else {
                "Map<String, Any?>".to_string()
            };
            let fn_name = unique_name(format!("register{}ModelResolver", upper_first(parent)));
            out.push(format!(
                "\n    /** Registers the `{parent}` model resolver (strong client type). */\n\
                 \x20   public fun {fn_name}(\n\
                 \x20       registry: RelayResolverRegistry,\n\
                 \x20       resolver: (id: String) -> {model_type},\n\
                 \x20   ) {{\n\
                 \x20       registry.register({}, \"{MODEL_INSTANCE_FIELD}\") {{ dep, _ ->\n\
                 \x20           resolver(dep?.get(\"id\") as? String ?: error(\"Model resolver for '{parent}' requires an id\"))\n\
                 \x20       }}\n\
                 \x20   }}",
                quote_kotlin(parent),
            ));
            continue;
        }

        let field = r.field_name.lookup();
        let suffix = if name_counts.get(&r.field_name).copied().unwrap_or(0) > 1 {
            upper_first(parent)
        } else {
            String::new()
        };
        let fn_name = unique_name(format!("register{}{suffix}Resolver", upper_first(field)));
        let field_type = r.field_id.map(|id| &schema.field(id).type_);
        let return_type = match field_type {
            Some(ft) => kotlin_type_for_type_ref(ft, schema, project_config, artifact_name),
            None => "Any?".to_string(),
        };

        let is_model_dep = r
            .root_fragment
            .is_some_and(|f| f.lookup().ends_with(MODEL_INSTANCE_FRAGMENT_SUFFIX));
        let (dep_type, dep_expr) = if is_model_dep
            && schema
                .get_type(r.parent_type_name)
                .is_some_and(|t| is_resolver_object_type(t, schema))
        {
            let cls = resolver_data_class_name(artifact_name, parent);
            (
                format!("{cls}?"),
                format!(
                    "(dep?.get(\"{MODEL_INSTANCE_FIELD}\") as? {cls}) ?: (dep?.get(\"{MODEL_INSTANCE_FIELD}\") as? Map<String, Any?>)?.let {{ {cls}.fromMap(it) }}"
                ),
            )
        } else if is_model_dep {
            (
                "Map<String, Any?>?".to_string(),
                format!("dep?.get(\"{MODEL_INSTANCE_FIELD}\") as? Map<String, Any?>"),
            )
        } else if let Some(frag) = r.root_fragment {
            let frag_ident = kotlin_ident(frag.lookup());
            (
                format!("{}_Data?", frag.lookup()),
                format!("dep?.let {{ raw -> {frag_ident}.parseData(raw) }}"),
            )
        } else {
            ("Map<String, Any?>?".to_string(), "dep".to_string())
        };

        let call_expr = format!("resolver({dep_expr}, args)");
        let result_expr = if r.is_client_edge_backing && !r.is_weak_client_edge_backing {
            if r.is_output_type_edge_backing {
                match field_type {
                    Some(ft) => to_map_expr(&call_expr, ft, schema, 0),
                    None => call_expr,
                }
            } else {
                match field_type {
                    Some(ft) => client_edge_id_expr(&call_expr, ft, schema, shapes, 0),
                    None => call_expr,
                }
            }
        } else {
            call_expr
        };

        let suppress_attr = if is_model_dep {
            "    @Suppress(\"UNCHECKED_CAST\")\n"
        } else {
            ""
        };
        out.push(format!(
            "\n    /** Registers the `{parent}.{field}` Relay Resolver implementation. */\n\
             {suppress_attr}\
             \x20   public fun {fn_name}(\n\
             \x20       registry: RelayResolverRegistry,\n\
             \x20       resolver: (dep: {dep_type}, args: Map<String, Any?>) -> {return_type},\n\
             \x20   ) {{\n\
             \x20       registry.register({}, {}) {{ dep, args ->\n\
             \x20           {result_expr}\n\
             \x20       }}\n\
             \x20   }}",
            quote_kotlin(parent),
            quote_kotlin(field),
        ));
    }
    out
}

fn client_edge_id_expr(
    expr: &str,
    type_ref: &TypeReference<Type>,
    schema: &SDLSchema,
    shapes: &IndexMap<StringKey, ResolverDataShape>,
    depth: usize,
) -> String {
    match type_ref {
        TypeReference::NonNull(inner) => match inner.as_ref() {
            TypeReference::Named(t) if is_resolver_object_type(*t, schema) => {
                let tname = schema.get_type_name(*t);
                if resolver_data_fields(tname, schema, shapes.get(&tname))
                    .iter()
                    .any(|(n, _)| n.lookup() == "id")
                {
                    format!("({expr}).let {{ mapOf(\"id\" to it.id) }}")
                } else {
                    expr.to_string()
                }
            }
            TypeReference::List(elem) => {
                let item = format!("item{depth}");
                let inner_expr = client_edge_id_expr(&item, elem, schema, shapes, depth + 1);
                if inner_expr == item {
                    expr.to_string()
                } else {
                    format!("({expr}).map {{ {item} -> {inner_expr} }}")
                }
            }
            _ => expr.to_string(),
        },
        TypeReference::Named(t) if is_resolver_object_type(*t, schema) => {
            let tname = schema.get_type_name(*t);
            if resolver_data_fields(tname, schema, shapes.get(&tname))
                .iter()
                .any(|(n, _)| n.lookup() == "id")
            {
                format!("({expr})?.let {{ mapOf(\"id\" to it.id) }}")
            } else {
                expr.to_string()
            }
        }
        TypeReference::List(elem) => {
            let item = format!("item{depth}");
            let inner_expr = client_edge_id_expr(&item, elem, schema, shapes, depth + 1);
            if inner_expr == item {
                expr.to_string()
            } else {
                format!("({expr})?.map {{ {item} -> {inner_expr} }}")
            }
        }
        _ => expr.to_string(),
    }
}

fn to_map_expr(
    expr: &str,
    type_ref: &TypeReference<Type>,
    schema: &SDLSchema,
    depth: usize,
) -> String {
    match type_ref {
        TypeReference::NonNull(inner) => match inner.as_ref() {
            TypeReference::Named(t) if is_resolver_object_type(*t, schema) => {
                format!("({expr}).toMap()")
            }
            TypeReference::Named(Type::Enum(id)) => {
                let ename = schema.enum_(*id).name.item.lookup();
                format!("{ename}.wireNameOf({expr})")
            }
            TypeReference::List(elem) => {
                let item = format!("item{depth}");
                let inner_expr = to_map_expr(&item, elem, schema, depth + 1);
                if inner_expr == item {
                    expr.to_string()
                } else {
                    format!("({expr}).map {{ {item} -> {inner_expr} }}")
                }
            }
            _ => expr.to_string(),
        },
        TypeReference::Named(t) if is_resolver_object_type(*t, schema) => {
            format!("({expr})?.toMap()")
        }
        TypeReference::Named(Type::Enum(id)) => {
            let ename = schema.enum_(*id).name.item.lookup();
            format!("({expr})?.let {{ {ename}.wireNameOf(it) }}")
        }
        TypeReference::List(elem) => {
            let item = format!("item{depth}");
            let inner_expr = to_map_expr(&item, elem, schema, depth + 1);
            if inner_expr == item {
                expr.to_string()
            } else {
                format!("({expr})?.map {{ {item} -> {inner_expr} }}")
            }
        }
        _ => expr.to_string(),
    }
}

fn kotlin_type_for_type_ref(
    type_ref: &TypeReference<Type>,
    schema: &SDLSchema,
    project_config: &ProjectConfig,
    artifact_name: &str,
) -> String {
    match type_ref {
        TypeReference::NonNull(inner) => {
            kotlin_type_non_null(inner, schema, project_config, artifact_name)
        }
        other => format!(
            "{}?",
            kotlin_type_non_null(other, schema, project_config, artifact_name)
        ),
    }
}

fn kotlin_type_non_null(
    type_ref: &TypeReference<Type>,
    schema: &SDLSchema,
    project_config: &ProjectConfig,
    artifact_name: &str,
) -> String {
    match type_ref {
        TypeReference::NonNull(inner) => {
            kotlin_type_non_null(inner, schema, project_config, artifact_name)
        }
        TypeReference::List(elem) => format!(
            "List<{}>",
            kotlin_type_for_type_ref(elem, schema, project_config, artifact_name)
        ),
        TypeReference::Named(t) => match *t {
            Type::Scalar(id) => {
                let name = schema.scalar(id).name.item;
                match name.lookup() {
                    "ID" | "String" => "String".to_string(),
                    "Int" => "Int".to_string(),
                    "Float" => "Double".to_string(),
                    "Boolean" => "Boolean".to_string(),
                    "RelayResolverValue" => "Any".to_string(),
                    _ => match project_config
                        .typegen_config
                        .custom_scalar_types
                        .get(&name)
                    {
                        Some(CustomType::Name(custom)) => custom.lookup().to_string(),
                        Some(CustomType::Path(import)) => import.name.lookup().to_string(),
                        None => "Any".to_string(),
                    },
                }
            }
            Type::Enum(id) => schema.enum_(id).name.item.lookup().to_string(),
            Type::Object(_) | Type::Interface(_) | Type::Union(_) => {
                resolver_data_class_name(artifact_name, schema.get_type_name(*t).lookup())
            }
            Type::InputObject(id) => schema.input_object(id).name.item.lookup().to_string(),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_type_ref_expr(
    access: &str,
    type_ref: &TypeReference<Type>,
    schema: &SDLSchema,
    project_config: &ProjectConfig,
    artifact_name: &str,
    field_label: &str,
    depth: usize,
) -> String {
    let (inner, strict) = match type_ref {
        TypeReference::NonNull(inner) => (inner.as_ref(), true),
        other => (other, false),
    };
    let null_err = format!("error(\"Relay resolver field '{field_label}' was null\")");
    match inner {
        TypeReference::List(elem) => {
            let item = format!("item{depth}");
            let elem_expr = parse_type_ref_expr(
                &item,
                elem,
                schema,
                project_config,
                artifact_name,
                field_label,
                depth + 1,
            );
            if strict {
                format!("(({access} as? List<*>) ?: {null_err}).map {{ {item} -> {elem_expr} }}")
            } else {
                format!("({access} as? List<*>)?.map {{ {item} -> {elem_expr} }}")
            }
        }
        TypeReference::Named(t) => match *t {
            Type::Scalar(id) => {
                let name = schema.scalar(id).name.item;
                match name.lookup() {
                    "ID" | "String" => wrap_cast(access, "String", strict, &null_err),
                    "Int" => {
                        let e = format!("({access} as? Number)?.toInt()");
                        if strict { format!("({e}) ?: {null_err}") } else { e }
                    }
                    "Float" => {
                        let e = format!("({access} as? Number)?.toDouble()");
                        if strict { format!("({e}) ?: {null_err}") } else { e }
                    }
                    "Boolean" => wrap_cast(access, "Boolean", strict, &null_err),
                    "RelayResolverValue" => {
                        if strict { format!("{access} ?: {null_err}") } else { access.to_string() }
                    }
                    _ => {
                        let kt = kotlin_type_non_null(inner, schema, project_config, artifact_name);
                        if kt == "Any" {
                            if strict { format!("{access} ?: {null_err}") } else { access.to_string() }
                        } else {
                            wrap_cast(access, &kt, strict, &null_err)
                        }
                    }
                }
            }
            Type::Enum(id) => {
                let ename = schema.enum_(id).name.item.lookup();
                let single = format!(
                    "({access} as? {ename}) ?: ({access} as? String)?.let {{ {ename}.safeValueOf(it) }}"
                );
                if strict {
                    format!("({single}) ?: {null_err}")
                } else {
                    single
                }
            }
            Type::Object(_) | Type::Interface(_) | Type::Union(_) => {
                let cls = resolver_data_class_name(artifact_name, schema.get_type_name(*t).lookup());
                let single = format!(
                    "({access} as? {cls}) ?: ({access} as? Map<String, Any?>)?.let {{ {cls}.fromMap(it) }}"
                );
                if strict {
                    format!("({single}) ?: {null_err}")
                } else {
                    single
                }
            }
            Type::InputObject(_) => access.to_string(),
        },
        TypeReference::NonNull(_) => unreachable!(),
    }
}

fn wrap_cast(access: &str, kt_type: &str, strict: bool, null_err: &str) -> String {
    if strict {
        format!("({access} as? {kt_type}) ?: {null_err}")
    } else {
        format!("{access} as? {kt_type}")
    }
}

fn is_resolver_object_type(type_: Type, _schema: &SDLSchema) -> bool {
    matches!(type_, Type::Object(_) | Type::Interface(_) | Type::Union(_))
}

fn resolver_data_class_name(artifact_name: &str, type_name: &str) -> String {
    format!("{artifact_name}_{type_name}_ResolverData")
}

fn upper_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
    }
}

fn kotlin_ident(name: &str) -> String {
    if KOTLIN_KEYWORDS.contains(&name) {
        format!("`{name}`")
    } else {
        name.to_string()
    }
}

fn quote_kotlin(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$");
    format!("\"{escaped}\"")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use common::ConsoleLogger;
    use common::FeatureFlags;
    use common::SourceLocationKey;
    use graphql_ir::Program;
    use graphql_ir::build;
    use graphql_syntax::parse_executable;
    use relay_codegen::Printer;
    use relay_config::ProjectName;
    use relay_test_schema::get_test_schema_with_extensions;
    use relay_transforms::apply_transforms;
    use relay_typegen::FragmentLocations;
    use relay_typegen::TypegenConfig;
    use relay_typegen::TypegenLanguage;

    use crate::artifact_content::kotlin_content::generate_kotlin_fragment;
    use crate::artifact_content::kotlin_content::generate_kotlin_operation;
    use crate::config::Config;
    use crate::config::ProjectConfig;

    fn compile_kotlin(
        source: &str,
        extensions: &str,
        compose_immutable: bool,
    ) -> (Arc<schema::SDLSchema>, relay_transforms::Programs, Config, ProjectConfig) {
        let schema = get_test_schema_with_extensions(extensions);
        let source_location = SourceLocationKey::standalone("test.graphql");
        let ast = parse_executable(source, source_location).expect("parse_executable");
        let ir = build(&schema, &ast.definitions).expect("build ir");
        let program = Program::from_definitions(Arc::clone(&schema), ir);
        let project_config = ProjectConfig {
            name: ProjectName::default(),
            typegen_config: TypegenConfig {
                language: TypegenLanguage::Kotlin,
                kotlin_package: Some("com.example.generated".to_string()),
                kotlin_compose_immutable: compose_immutable,
                ..Default::default()
            },
            feature_flags: Arc::new(FeatureFlags::default()),
            ..Default::default()
        };
        let programs = apply_transforms(
            &project_config,
            Arc::new(program),
            Default::default(),
            Arc::new(ConsoleLogger),
            None,
            None,
            vec![],
        )
        .expect("apply_transforms");
        let config = Config::from_string_for_test(
            r#"{"sources": {"src": "default"}, "projects": {"default": {"schema": "schema.graphql", "language": "kotlin"}}}"#,
        )
        .expect("config");
        (schema, programs, config, project_config)
    }

    fn render_operation(
        name: &str,
        source: &str,
        extensions: &str,
        compose_immutable: bool,
    ) -> String {
        let (schema, programs, config, project_config) =
            compile_kotlin(source, extensions, compose_immutable);
        let mut printer = Printer::with_dedupe(&project_config);
        let op_name = graphql_ir::OperationDefinitionName(intern::string_key::Intern::intern(name));
        let norm = programs.normalization.operation(op_name).expect("norm op");
        let reader = programs.reader.operation(op_name).expect("reader op");
        let typegen = programs.typegen.operation(op_name).expect("typegen op");
        let fragment_locations = FragmentLocations::new(programs.reader.fragments());
        let bytes = generate_kotlin_operation(
            &config,
            &project_config,
            &mut printer,
            &schema,
            norm,
            reader,
            typegen,
            "hash123",
            &None,
            &None,
            false,
            &fragment_locations,
            Some(&programs.reader),
        )
        .expect("generate_kotlin_operation");
        String::from_utf8(bytes).unwrap()
    }

    fn render_fragment(
        name: &str,
        source: &str,
        extensions: &str,
        compose_immutable: bool,
    ) -> String {
        let (schema, programs, config, project_config) =
            compile_kotlin(source, extensions, compose_immutable);
        let mut printer = Printer::with_dedupe(&project_config);
        let frag_name =
            graphql_ir::FragmentDefinitionName(intern::string_key::Intern::intern(name));
        let reader = programs.reader.fragment(frag_name).expect("reader frag");
        let typegen = programs.typegen.fragment(frag_name).expect("typegen frag");
        let fragment_locations = FragmentLocations::new(programs.reader.fragments());
        let bytes = generate_kotlin_fragment(
            &config,
            &project_config,
            &mut printer,
            &schema,
            reader,
            typegen,
            Some(&"hash123".to_string()),
            false,
            &fragment_locations,
            Some(&programs.reader),
        )
        .expect("generate_kotlin_fragment");
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn scalar_resolver_and_client_extension_emit_typed_register_helper() {
        let source = r#"
            fragment UserGreeting_user on User {
                name
            }
            fragment UserCard_user on User {
                id
                greeting
                isSelected
            }
        "#;
        let extensions = r#"
            extend type User {
                isSelected: Boolean
                greeting: String @relay_resolver(fragment_name: "UserGreeting_user", import_path: "Client", has_output_type: true)
            }
        "#;
        let out = render_fragment("UserCard_user", source, extensions, false);
        assert!(
            out.contains("import io.relaykotlin.runtime.store.RelayResolverRegistry"),
            "missing RelayResolverRegistry import:\n{out}"
        );
        assert!(
            out.contains("public fun registerGreetingResolver("),
            "missing registerGreetingResolver:\n{out}"
        );
        assert!(
            out.contains("resolver: (dep: UserGreeting_user_Data?, args: Map<String, Any?>) -> String?"),
            "wrong signature:\n{out}"
        );
        assert!(
            out.contains("UserGreeting_user.parseData(raw)"),
            "missing typed dep parseData:\n{out}"
        );
    }

    #[test]
    fn weak_client_edge_limits_resolver_data_to_selected_fields_and_follows_spreads() {
        let source = r#"
            fragment LocalProfile____relay_model_instance on LocalProfile {
                __relay_model_instance
            }
            fragment ProfileExtra on LocalProfile {
                score
            }
            fragment UserProfile_user on User {
                name
            }
            query ProfileQuery {
                me {
                    profile {
                        displayName
                        ...ProfileExtra
                    }
                }
            }
        "#;
        let extensions = r#"
            scalar LocalProfileModel @__RelayCustomScalar(path: "LocalProfile", export_name: "LocalProfile")
            type LocalProfile @__RelayWeakObject {
                __relay_model_instance: LocalProfileModel! @relay_resolver(import_path: "LocalProfile", has_output_type: true)
                displayName: String @relay_resolver(fragment_name: "LocalProfile____relay_model_instance", import_path: "LocalProfile", inject_fragment_data: "__relay_model_instance", has_output_type: true)
                score: Int @relay_resolver(fragment_name: "LocalProfile____relay_model_instance", import_path: "LocalProfile", inject_fragment_data: "__relay_model_instance", has_output_type: true)
                secretNote: String @relay_resolver(fragment_name: "LocalProfile____relay_model_instance", import_path: "LocalProfile", inject_fragment_data: "__relay_model_instance", has_output_type: true)
            }
            extend type User {
                profile: LocalProfile @relay_resolver(fragment_name: "UserProfile_user", import_path: "Client", has_output_type: true)
            }
        "#;
        let out = render_operation("ProfileQuery", source, extensions, true);
        assert!(
            out.contains("@androidx.compose.runtime.Immutable\npublic data class ProfileQuery_LocalProfile_ResolverData("),
            "missing Immutable ResolverData:\n{out}"
        );
        assert!(
            out.contains("public val displayName: String? = null,"),
            "missing selected displayName:\n{out}"
        );
        assert!(
            out.contains("public val score: Int? = null,"),
            "missing spread-selected score:\n{out}"
        );
        assert!(
            !out.contains("secretNote"),
            "unselected schema field secretNote must NOT be exposed:\n{out}"
        );
        assert!(
            out.contains("public fun registerProfileResolver("),
            "missing registerProfileResolver:\n{out}"
        );
        assert!(
            out.contains("public fun registerDisplayNameResolver("),
            "missing registerDisplayNameResolver:\n{out}"
        );
        assert!(
            out.contains("dep?.get(\"__relay_model_instance\") as? ProfileQuery_LocalProfile_ResolverData"),
            "missing model instance unwrap:\n{out}"
        );
    }

    #[test]
    fn strong_and_server_client_edges_emit_model_resolver_and_id_conversion() {
        let source = r#"
            fragment BestFriend_user on User {
                id
            }
            query EdgeQuery {
                me {
                    bestFriend @waterfall {
                        id
                        name
                    }
                }
                savedFilter {
                    label
                }
            }
        "#;
        let extensions = r#"
            type SavedFilter @__RelayResolverModel {
                id: ID!
                __relay_model_instance: RelayResolverValue! @relay_resolver(fragment_name: "SavedFilter__id", import_path: "SavedFilter", inject_fragment_data: "id")
                label: String @relay_resolver(fragment_name: "SavedFilter____relay_model_instance", import_path: "SavedFilter", inject_fragment_data: "__relay_model_instance", has_output_type: true)
                internalTag: String @relay_resolver(fragment_name: "SavedFilter____relay_model_instance", import_path: "SavedFilter", inject_fragment_data: "__relay_model_instance", has_output_type: true)
            }
            extend type Query {
                savedFilter: SavedFilter @relay_resolver(import_path: "Client")
            }
            extend type User {
                bestFriend: User @relay_resolver(fragment_name: "BestFriend_user", import_path: "Client")
            }
        "#;
        let out = render_operation("EdgeQuery", source, extensions, false);
        assert!(
            out.contains("public data class EdgeQuery_SavedFilter_ResolverData("),
            "missing SavedFilter ResolverData:\n{out}"
        );
        assert!(
            out.contains("public val id: String,"),
            "missing id on strong ResolverData:\n{out}"
        );
        assert!(
            out.contains("public val label: String? = null,"),
            "missing selected label:\n{out}"
        );
        assert!(
            !out.contains("internalTag"),
            "unselected internalTag must NOT be exposed:\n{out}"
        );
        assert!(
            out.contains("public fun registerSavedFilterModelResolver("),
            "missing registerSavedFilterModelResolver:\n{out}"
        );
        assert!(
            out.contains("public fun registerSavedFilterResolver("),
            "missing registerSavedFilterResolver:\n{out}"
        );
        assert!(
            out.contains("mapOf(\"id\" to it.id)"),
            "missing id map conversion for strong/server edge:\n{out}"
        );
        assert!(
            out.contains("public data class EdgeQuery_User_ResolverData("),
            "missing server edge User ResolverData:\n{out}"
        );
        assert!(
            out.contains("public fun registerBestFriendResolver("),
            "missing registerBestFriendResolver:\n{out}"
        );
    }

    #[test]
    fn output_type_resolver_limits_fields_to_selection() {
        let source = r#"
            fragment PopStar_user on User {
                name
            }
            fragment OutputType_user on User {
                pop_star_name {
                    name
                }
            }
        "#;
        let extensions = r#"
            type ClientUser {
                name: String
                unusedField: Int
            }
            extend type User {
                pop_star_name: ClientUser @relay_resolver(fragment_name: "PopStar_user", import_path: "PopStar", has_output_type: true)
            }
        "#;
        let out = render_fragment("OutputType_user", source, extensions, false);
        assert!(
            out.contains("public data class OutputType_user_ClientUser_ResolverData("),
            "missing @outputType ResolverData:\n{out}"
        );
        assert!(
            out.contains("public val name: String? = null,"),
            "missing selected name:\n{out}"
        );
        assert!(
            !out.contains("unusedField"),
            "unselected unusedField must NOT be exposed:\n{out}"
        );
        assert!(
            out.contains("public fun registerPop_star_nameResolver("),
            "missing registerPop_star_nameResolver:\n{out}"
        );
    }

    #[test]
    fn nested_object_in_weak_model_limits_fields_and_does_not_leak_schema_graph() {
        let source = r#"
            fragment LocalProfile____relay_model_instance on LocalProfile {
                __relay_model_instance
            }
            fragment UserProfile_user on User {
                name
            }
            query NestedQuery {
                me {
                    profile {
                        displayName
                        address {
                            city
                        }
                    }
                }
            }
        "#;
        let extensions = r#"
            scalar LocalProfileModel @__RelayCustomScalar(path: "LocalProfile", export_name: "LocalProfile")
            type GeoPoint {
                lat: Float
                lng: Float
            }
            type LocalAddress {
                city: String
                zipCode: String
                geo: GeoPoint
            }
            type LocalProfile @__RelayWeakObject {
                __relay_model_instance: LocalProfileModel! @relay_resolver(import_path: "LocalProfile", has_output_type: true)
                displayName: String @relay_resolver(fragment_name: "LocalProfile____relay_model_instance", import_path: "LocalProfile", inject_fragment_data: "__relay_model_instance", has_output_type: true)
                address: LocalAddress @relay_resolver(fragment_name: "LocalProfile____relay_model_instance", import_path: "LocalProfile", inject_fragment_data: "__relay_model_instance", has_output_type: true)
            }
            extend type User {
                profile: LocalProfile @relay_resolver(fragment_name: "UserProfile_user", import_path: "Client", has_output_type: true)
            }
        "#;
        let out = render_operation("NestedQuery", source, extensions, false);
        assert!(
            out.contains("public data class NestedQuery_LocalAddress_ResolverData("),
            "missing LocalAddress ResolverData:\n{out}"
        );
        assert!(
            out.contains("public val city: String? = null,"),
            "missing selected city:\n{out}"
        );
        assert!(
            !out.contains("zipCode"),
            "unselected zipCode leaked into LocalAddress_ResolverData:\n{out}"
        );
        assert!(
            !out.contains("GeoPoint"),
            "unselected nested type GeoPoint leaked:\n{out}"
        );
    }

    #[test]
    fn output_type_split_operation_has_valid_kotlin_identifiers_and_no_dangling_variables() {
        let source = r#"
            fragment PopStar_user on User {
                name
            }
            fragment OutputType_user on User {
                pop_star_name {
                    name
                }
            }
        "#;
        let extensions = r#"
            type ClientUser {
                name: String
            }
            extend type User {
                pop_star_name: ClientUser @relay_resolver(fragment_name: "PopStar_user", import_path: "PopStar", has_output_type: true)
            }
        "#;
        let (schema, programs, config, project_config) =
            compile_kotlin(source, extensions, false);
        let mut printer = Printer::with_dedupe(&project_config);
        let op_name = graphql_ir::OperationDefinitionName(intern::string_key::Intern::intern(
            "User__pop_star_name$normalization",
        ));
        let norm = programs.normalization.operation(op_name).expect("split norm op");
        let fragment_locations = FragmentLocations::new(programs.reader.fragments());
        let bytes = crate::artifact_content::kotlin_content::generate_kotlin_split_operation(
            &config,
            &project_config,
            &mut printer,
            &schema,
            norm,
            &Some(Arc::clone(norm)),
            None,
            &fragment_locations,
            false,
        )
        .expect("generate_kotlin_split_operation");
        let out = String::from_utf8(bytes).unwrap();
        assert!(
            !out.contains("public object User__pop_star_name$normalization"),
            "invalid `$` in Kotlin object identifier:\n{out}"
        );
        assert!(
            out.contains("public object User__pop_star_name_NormalizationOperation"),
            "missing sanitized split operation object:\n{out}"
        );
        assert!(
            !out.contains(": RelayVariables<User__pop_star_name_Normalization>"),
            "dangling RelayVariables<User__pop_star_name_Normalization>:\n{out}"
        );
    }

    #[test]
    fn abstract_resolver_type_preserves_selected_concrete_inline_fragment_fields() {
        let source = r#"
            fragment Card_user on User {
                name
            }
            fragment AbstractCard_user on User {
                featuredCard {
                    title
                    ... on PhotoCard {
                        imageUrl
                    }
                }
            }
        "#;
        let extensions = r#"
            interface ClientCard {
                title: String
            }
            type PhotoCard implements ClientCard {
                title: String
                imageUrl: String
                unusedSecret: String
            }
            extend type User {
                featuredCard: ClientCard @relay_resolver(fragment_name: "Card_user", import_path: "Card", has_output_type: true)
            }
        "#;
        let out = render_fragment("AbstractCard_user", source, extensions, false);
        let resolver_data_start = out
            .find("public data class AbstractCard_user_ClientCard_ResolverData(")
            .unwrap_or_else(|| panic!("missing ClientCard ResolverData:\n{out}"));
        let resolver_data_section = &out[resolver_data_start..];
        let resolver_data_end = resolver_data_section
            .find("public object AbstractCard_user")
            .unwrap_or(resolver_data_section.len());
        let resolver_data_class = &resolver_data_section[..resolver_data_end];
        assert!(
            resolver_data_class.contains("public val __typename: String? = null,"),
            "missing __typename on abstract ResolverData:\n{resolver_data_class}"
        );
        assert!(
            resolver_data_class.contains("public val title: String? = null,"),
            "missing common field title:\n{resolver_data_class}"
        );
        assert!(
            resolver_data_class.contains("public val imageUrl: String? = null,"),
            "concrete inline fragment field imageUrl was silently dropped:\n{resolver_data_class}"
        );
        assert!(
            !resolver_data_class.contains("unusedSecret"),
            "unselected concrete field unusedSecret must NOT be exposed:\n{resolver_data_class}"
        );
    }

    #[test]
    fn enum_field_roundtrips_via_wire_name_and_conditional_non_null_is_nullable() {
        let source = r#"
            fragment LocalProfile____relay_model_instance on LocalProfile {
                __relay_model_instance
            }
            fragment UserProfile_user on User {
                name
            }
            query EnumCondQuery($showTitle: Boolean!) {
                me {
                    profile {
                        status
                        requiredTitle @include(if: $showTitle)
                    }
                }
            }
        "#;
        let extensions = r#"
            enum ProfileStatus {
                ACTIVE
                INACTIVE
            }
            scalar LocalProfileModel @__RelayCustomScalar(path: "LocalProfile", export_name: "LocalProfile")
            type LocalProfile @__RelayWeakObject {
                __relay_model_instance: LocalProfileModel! @relay_resolver(import_path: "LocalProfile", has_output_type: true)
                status: ProfileStatus @relay_resolver(fragment_name: "LocalProfile____relay_model_instance", import_path: "LocalProfile", inject_fragment_data: "__relay_model_instance", has_output_type: true)
                requiredTitle: String! @relay_resolver(fragment_name: "LocalProfile____relay_model_instance", import_path: "LocalProfile", inject_fragment_data: "__relay_model_instance", has_output_type: true)
            }
            extend type User {
                profile: LocalProfile @relay_resolver(fragment_name: "UserProfile_user", import_path: "Client", has_output_type: true)
            }
        "#;
        let out = render_operation("EnumCondQuery", source, extensions, false);
        assert!(
            out.contains("ProfileStatus.wireNameOf("),
            "toMap must serialize enum via wireNameOf:\n{out}"
        );
        assert!(
            out.contains("as? ProfileStatus"),
            "fromMap should accept typed enum or wire string:\n{out}"
        );
        assert!(
            out.contains("public val requiredTitle: String? = null,"),
            "conditional non-null field must be nullable so fromMap does not throw:\n{out}"
        );
    }
}
