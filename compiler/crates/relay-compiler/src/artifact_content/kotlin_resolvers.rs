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
//! in model context and concrete inline fragments on interfaces/unions), never
//! the full schema type.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt::Write;

use common::NamedItem;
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
const RELAY_RESOLVER_MODEL_DIRECTIVE: &str = "__RelayResolverModel";

const KOTLIN_KEYWORDS: &[&str] = &[
    "as", "break", "class", "continue", "do", "else", "false", "for", "fun", "if", "in",
    "interface", "is", "null", "object", "package", "return", "super", "this", "throw", "true",
    "try", "typealias", "typeof", "val", "var", "when", "while",
];

#[derive(Default, Debug)]
pub struct KotlinResolverEmit {
    /// Top-level `<Artifact>_<Type>_ResolverData` classes (with `toMap`/`fromMap`).
    pub data_classes: String,
    /// `register<Field>Resolver` / `register<Type>ModelResolver` members
    /// emitted inside the artifact object.
    pub register_helpers: Vec<String>,
}

#[derive(Clone, PartialEq, Eq)]
enum ConcreteFieldType {
    Single(TypeReference<Type>),
    /// Two concrete branches of an interface/union selected the same field name
    /// with incompatible GraphQL types; widen to `Any?` to avoid misparsing.
    Conflicting,
}

#[derive(Clone)]
enum ResolverFieldType {
    Typed(TypeReference<Type>),
    AnyNullable,
}

#[derive(Default)]
struct ResolverDataShape {
    /// A fragment spread inside model context could not be resolved (e.g.
    /// `reader_program` was `None`). Keep `raw: Map<String, Any?>` alongside
    /// known selected fields rather than leaking unselected schema fields.
    has_unresolved_spread: bool,
    include_id: bool,
    selected: IndexSet<StringKey>,
    /// Any field selected at least once under `@include`/`@skip` or a narrowing
    /// inline fragment/spread. Always emitted nullable so conditional-only
    /// instances never throw in `fromMap`.
    ever_conditional: IndexSet<StringKey>,
    /// Selected fields from concrete inline fragments on an interface/union
    /// (`... on PhotoCard { url }`).
    concrete_fields: IndexMap<StringKey, ConcreteFieldType>,
}

impl ResolverDataShape {
    fn record_selected(&mut self, name: StringKey, in_condition: bool) {
        self.selected.insert(name);
        if in_condition {
            self.ever_conditional.insert(name);
        }
    }

    fn record_concrete_field(&mut self, field: &Field) {
        let name = field.name.item;
        let name_str = name.lookup();
        if name_str == MODEL_INSTANCE_FIELD
            || name_str == "__typename"
            || field_has_required_args(field)
        {
            return;
        }
        let nullable_type = make_nullable(&field.type_);
        match self.concrete_fields.get_mut(&name) {
            None => {
                self.concrete_fields
                    .insert(name, ConcreteFieldType::Single(nullable_type));
            }
            Some(ConcreteFieldType::Single(existing)) if *existing == nullable_type => {}
            Some(entry) => {
                *entry = ConcreteFieldType::Conflicting;
            }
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
    if is_synthetic_resolver_fragment(artifact_name, schema) {
        return KotlinResolverEmit::default();
    }

    let mut found = Vec::new();
    let mut visited_resolver_spreads = HashSet::new();
    find_resolvers(
        selections,
        parent_type,
        false,
        schema,
        reader_program,
        &mut visited_resolver_spreads,
        &mut found,
    );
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

/// Only skip compiler-synthesized resolver root fragments:
/// `<ClientModel>____relay_model_instance` and `<StrongModel>__id`.
/// A user fragment legitimately named `User__id` on a server type is NOT skipped.
fn is_synthetic_resolver_fragment(artifact_name: &str, schema: &SDLSchema) -> bool {
    if let Some(prefix) = artifact_name.strip_suffix(MODEL_INSTANCE_FRAGMENT_SUFFIX)
        && let Some(Type::Object(id)) = schema.get_type(prefix.intern())
    {
        return schema
            .object(id)
            .fields
            .iter()
            .any(|fid| schema.field(*fid).name.item.lookup() == MODEL_INSTANCE_FIELD);
    }
    if let Some(prefix) = artifact_name.strip_suffix("__id")
        && let Some(Type::Object(id)) = schema.get_type(prefix.intern())
    {
        return schema
            .object(id)
            .directives
            .named(common::DirectiveName(RELAY_RESOLVER_MODEL_DIRECTIVE.intern()))
            .is_some();
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn find_resolvers(
    selections: &[Selection],
    parent_type: Type,
    in_model_context: bool,
    schema: &SDLSchema,
    reader_program: Option<&Program>,
    visited_spreads: &mut HashSet<FragmentDefinitionName>,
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
                } else if in_model_context
                    && visited_spreads.insert(spread.fragment.item)
                    && let Some(frag) = reader_program.and_then(|p| p.fragment(spread.fragment.item))
                {
                    find_resolvers(
                        &frag.selections,
                        frag.type_condition,
                        true,
                        schema,
                        reader_program,
                        visited_spreads,
                        out,
                    );
                }
            }
            Selection::LinkedField(linked) => {
                let child_type = schema.field(linked.definition.item).type_.inner();
                find_resolvers(
                    &linked.selections,
                    child_type,
                    in_model_context,
                    schema,
                    reader_program,
                    visited_spreads,
                    out,
                );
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
                    let is_output_type = is_client_obj
                        && !has_model_resolvers
                        && backing_meta.is_some_and(|m| {
                            matches!(
                                m.output_type_info,
                                ResolverOutputTypeInfo::Composite(ref info)
                                    if info.weak_object_instance_field.is_none()
                            )
                        });
                    let is_weak = is_client_obj && !has_model_resolvers && !is_output_type;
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
                    find_resolvers(
                        &edge.linked_field.selections,
                        child_type,
                        is_client_obj,
                        schema,
                        reader_program,
                        visited_spreads,
                        out,
                    );
                } else {
                    let next_type = inline.type_condition.unwrap_or(parent_type);
                    find_resolvers(
                        &inline.selections,
                        next_type,
                        in_model_context,
                        schema,
                        reader_program,
                        visited_spreads,
                        out,
                    );
                }
            }
            Selection::Condition(cond) => {
                find_resolvers(
                    &cond.selections,
                    parent_type,
                    in_model_context,
                    schema,
                    reader_program,
                    visited_spreads,
                    out,
                );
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
        Some(parent_type)
    } else {
        None
    };

    // Memoize visited (fragment, model_type, in_output_type, in_condition) to
    // prevent both cycles and exponential diamond spread traversal.
    let mut visited_spreads = HashSet::new();
    walk_shapes(
        selections,
        parent_type,
        root_model_type,
        false,
        false,
        schema,
        reader_program,
        &mut visited_spreads,
        &mut shapes,
    );
    shapes
}

/// True when `target` actually narrows `enclosing` (i.e. `enclosing` is NOT a
/// subtype of `target`). Widening/supertype fragments (e.g. `fragment F on Node`
/// spread on `LocalProfile implements Node`) do NOT narrow and must not demote
/// non-null fields to nullable.
fn type_narrows(schema: &SDLSchema, target: Type, enclosing: Type) -> bool {
    if target == enclosing {
        return false;
    }
    match (enclosing, target) {
        (Type::Object(obj_id), Type::Interface(iface_id)) => {
            !schema.object(obj_id).interfaces.contains(&iface_id)
        }
        (Type::Object(obj_id), Type::Union(union_id)) => {
            !schema.union(union_id).members.contains(&obj_id)
        }
        (Type::Interface(enc_id), Type::Interface(tgt_id)) => {
            !schema.interface(enc_id).interfaces.contains(&tgt_id)
        }
        _ => true,
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_shapes(
    selections: &[Selection],
    parent_type: Type,
    model_type: Option<Type>,
    in_output_type: bool,
    in_condition: bool,
    schema: &SDLSchema,
    reader_program: Option<&Program>,
    visited_spreads: &mut HashSet<(FragmentDefinitionName, Option<StringKey>, bool, bool)>,
    shapes: &mut IndexMap<StringKey, ResolverDataShape>,
) {
    let parent_name = schema.get_type_name(parent_type);
    let model_name = model_type.map(|t| schema.get_type_name(t));
    for selection in selections {
        match selection {
            Selection::ScalarField(scalar) => {
                let field = schema.field(scalar.definition.item);
                if let (Some(mt), Some(mt_name)) = (model_type, model_name) {
                    let shape = shapes.entry(mt_name).or_default();
                    shape.record_selected(field.name.item, in_condition);
                    if type_narrows(schema, parent_type, mt) {
                        shape.record_concrete_field(field);
                    }
                }
            }
            Selection::FragmentSpread(spread) => {
                if let Some(meta) = RelayResolverMetadata::find(&spread.directives) {
                    let field = meta.field(schema);
                    let field_name = field.name.item;
                    if let (Some(mt), Some(mt_name)) = (model_type, model_name) {
                        let shape = shapes.entry(mt_name).or_default();
                        shape.record_selected(field_name, in_condition);
                        if type_narrows(schema, parent_type, mt) {
                            shape.record_concrete_field(field);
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
                } else if let (Some(mt), Some(mt_name)) = (model_type, model_name) {
                    if let Some(frag) = reader_program.and_then(|p| p.fragment(spread.fragment.item))
                    {
                        let narrows = type_narrows(schema, frag.type_condition, mt);
                        let next_cond = in_condition || narrows;
                        let key = (spread.fragment.item, Some(mt_name), in_output_type, next_cond);
                        if visited_spreads.insert(key) {
                            walk_shapes(
                                &frag.selections,
                                frag.type_condition,
                                Some(mt),
                                in_output_type,
                                next_cond,
                                schema,
                                reader_program,
                                visited_spreads,
                                shapes,
                            );
                        }
                    } else {
                        shapes.entry(mt_name).or_default().has_unresolved_spread = true;
                    }
                }
            }
            Selection::LinkedField(linked) => {
                let field = schema.field(linked.definition.item);
                if let (Some(mt), Some(mt_name)) = (model_type, model_name) {
                    let shape = shapes.entry(mt_name).or_default();
                    shape.record_selected(field.name.item, in_condition);
                    if type_narrows(schema, parent_type, mt) {
                        shape.record_concrete_field(field);
                    }
                }
                let child_type = field.type_.inner();
                // Inside any model context (weak, strong, or @outputType), a nested
                // linked object field carries ONLY its selected sub-fields.
                let next_model = if model_type.is_some() && is_resolver_object_type(child_type, schema) {
                    shapes.entry(schema.get_type_name(child_type)).or_default();
                    Some(child_type)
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
                    visited_spreads,
                    shapes,
                );
            }
            Selection::InlineFragment(inline) => {
                if let Some(edge) = ClientEdgeMetadata::find(inline) {
                    let (backing_meta, _) = extract_backing_resolver(edge.backing_field);
                    if let (Some(mt), Some(mt_name), Some(meta)) =
                        (model_type, model_name, backing_meta)
                    {
                        let field = meta.field(schema);
                        let shape = shapes.entry(mt_name).or_default();
                        shape.record_selected(field.name.item, in_condition);
                        if type_narrows(schema, parent_type, mt) {
                            shape.record_concrete_field(field);
                        }
                    }
                    let target_type = schema.field(edge.linked_field.definition.item).type_.inner();
                    let target_name = schema.get_type_name(target_type);
                    match &edge.metadata_directive {
                        ClientEdgeMetadataDirective::ClientObject {
                            model_resolvers, ..
                        } => {
                            let is_output_type = model_resolvers.is_empty()
                                && backing_meta.is_some_and(|m| {
                                    matches!(
                                        m.output_type_info,
                                        ResolverOutputTypeInfo::Composite(ref info)
                                            if info.weak_object_instance_field.is_none()
                                    )
                                });
                            let entry = shapes.entry(target_name).or_default();
                            if !model_resolvers.is_empty() {
                                entry.include_id = true;
                            }
                            walk_shapes(
                                &edge.linked_field.selections,
                                target_type,
                                Some(target_type),
                                is_output_type,
                                false,
                                schema,
                                reader_program,
                                visited_spreads,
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
                                visited_spreads,
                                shapes,
                            );
                        }
                    }
                } else {
                    let next_type = inline.type_condition.unwrap_or(parent_type);
                    let narrows = model_type.is_some_and(|mt| type_narrows(schema, next_type, mt));
                    walk_shapes(
                        &inline.selections,
                        next_type,
                        model_type,
                        in_output_type,
                        in_condition || narrows,
                        schema,
                        reader_program,
                        visited_spreads,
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
                    visited_spreads,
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
            if let ResolverFieldType::Typed(tr) = field_type {
                let inner = tr.inner();
                if is_resolver_object_type(inner, schema) {
                    let inner_name = schema.get_type_name(inner);
                    if !visited.contains(&inner_name) {
                        queue.push_back(inner_name);
                    }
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
) -> Vec<(StringKey, ResolverFieldType)> {
    let Some(type_) = schema.get_type(type_name) else {
        return Vec::new();
    };
    let field_ids: &[FieldID] = match type_ {
        Type::Object(id) => &schema.object(id).fields,
        Type::Interface(id) => &schema.interface(id).fields,
        // Unions have no common schema fields, only concrete inline-fragment fields.
        Type::Union(_) => &[],
        _ => return Vec::new(),
    };
    let mut fields: Vec<(StringKey, ResolverFieldType)> = Vec::new();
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
        let allowed = shape.is_some_and(|s| {
            s.selected.contains(&name) || (s.include_id && name_str == "id")
        });
        if !allowed {
            continue;
        }
        if name_str == "id" {
            has_id = true;
        }
        let is_conditional = shape.is_some_and(|s| {
            s.ever_conditional.contains(&name) && !(s.include_id && name_str == "id")
        });
        let effective_type = if is_conditional {
            make_nullable(&field.type_)
        } else {
            field.type_.clone()
        };
        seen.insert(name);
        fields.push((name, ResolverFieldType::Typed(effective_type)));
    }
    if let Some(s) = shape {
        for (name, entry) in &s.concrete_fields {
            if !seen.contains(name) {
                seen.insert(*name);
                let ft = match entry {
                    ConcreteFieldType::Single(tr) => ResolverFieldType::Typed(tr.clone()),
                    ConcreteFieldType::Conflicting => ResolverFieldType::AnyNullable,
                };
                fields.push((*name, ft));
            }
        }
    }
    if shape.is_some_and(|s| s.include_id) && !has_id {
        let id_type = TypeReference::NonNull(Box::new(TypeReference::Named(
            schema.get_type("ID".intern()).unwrap_or(type_),
        )));
        fields.insert(0, ("id".intern(), ResolverFieldType::Typed(id_type)));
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
    let has_typename = (is_abstract
        || shape.is_some_and(|s| s.selected.contains(&"__typename".intern())))
        && !fields.iter().any(|(n, _)| n.lookup() == "__typename");
    let has_raw = fields.is_empty() || shape.is_some_and(|s| s.has_unresolved_spread);

    let _ = writeln!(
        out,
        "/** Typed Relay Resolver data for GraphQL type `{}`. Limited to fields selected in this artifact.{} */",
        type_name.lookup(),
        if is_abstract {
            " Abstract type: `__typename` + selected common/concrete fields."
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
        let (kt_type, default_val) = match field_type {
            ResolverFieldType::AnyNullable => ("Any?".to_string(), " = null"),
            ResolverFieldType::Typed(tr) => {
                let kt = kotlin_type_for_type_ref(tr, schema, project_config, artifact_name);
                let def = if kt.ends_with('?') {
                    " = null"
                } else if tr.is_list() {
                    " = emptyList()"
                } else {
                    ""
                };
                (kt, def)
            }
        };
        let _ = writeln!(
            out,
            "    public val {}: {kt_type}{default_val},",
            kotlin_ident(field_name.lookup())
        );
    }
    if has_raw {
        let _ = writeln!(out, "    public val raw: Map<String, Any?> = emptyMap(),");
    }
    let _ = writeln!(out, ") {{");
    let _ = writeln!(out, "    public fun toMap(): Map<String, Any?> = buildMap {{");
    if has_raw {
        let _ = writeln!(out, "        putAll(raw)");
    }
    if has_typename {
        let _ = writeln!(out, "        __typename?.let {{ put(\"__typename\", it) }}");
    }
    for (field_name, field_type) in &fields {
        let ident = kotlin_ident(field_name.lookup());
        let wire = quote_kotlin(field_name.lookup());
        match field_type {
            ResolverFieldType::AnyNullable => {
                let _ = writeln!(out, "        {ident}?.let {{ put({wire}, it) }}");
            }
            ResolverFieldType::Typed(tr) => {
                emit_to_map_put(out, &ident, &wire, tr, schema);
            }
        }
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
        let expr = match field_type {
            ResolverFieldType::AnyNullable => access,
            ResolverFieldType::Typed(tr) => parse_type_ref_expr(
                &access,
                tr,
                schema,
                project_config,
                artifact_name,
                field_name.lookup(),
                0,
            ),
        };
        let _ = writeln!(out, "            {ident} = {expr},");
    }
    if has_raw {
        let _ = writeln!(out, "            raw = raw,");
    }
    let _ = writeln!(out, "        )");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}");
}

/// Emits one `buildMap` statement for a field, omitting `null` optional values
/// and `UNKNOWN__` enum sentinels so `toMap()` never pollutes wire maps.
fn emit_to_map_put(
    out: &mut String,
    ident: &str,
    wire: &str,
    type_ref: &TypeReference<Type>,
    schema: &SDLSchema,
) {
    match type_ref {
        TypeReference::NonNull(inner) => match inner.as_ref() {
            TypeReference::Named(Type::Enum(id)) => {
                let ename = schema.enum_(*id).name.item.lookup();
                let _ = writeln!(
                    out,
                    "        {ident}.takeUnless {{ it == {ename}.UNKNOWN__ }}?.let {{ put({wire}, {ename}.wireNameOf(it)) }}"
                );
            }
            _ => {
                let val_expr = to_map_expr(ident, type_ref, schema, 0);
                let _ = writeln!(out, "        put({wire}, {val_expr})");
            }
        },
        TypeReference::Named(Type::Enum(id)) => {
            let ename = schema.enum_(*id).name.item.lookup();
            let _ = writeln!(
                out,
                "        {ident}?.takeUnless {{ it == {ename}.UNKNOWN__ }}?.let {{ put({wire}, {ename}.wireNameOf(it)) }}"
            );
        }
        _ => {
            let inner_non_null = TypeReference::NonNull(Box::new(type_ref.clone()));
            let val_expr = to_map_expr("v", &inner_non_null, schema, 0);
            let _ = writeln!(out, "        {ident}?.let {{ v -> put({wire}, {val_expr}) }}");
        }
    }
}

fn resolver_richness(r: &FoundResolver) -> (bool, bool, bool) {
    (
        r.is_client_edge_backing,
        r.root_fragment.is_some(),
        r.field_id.is_some(),
    )
}

fn emit_register_helpers(
    artifact_name: &str,
    found: &[FoundResolver],
    shapes: &IndexMap<StringKey, ResolverDataShape>,
    schema: &SDLSchema,
    project_config: &ProjectConfig,
) -> Vec<String> {
    // Deduplicate by (parent, field, is_model_resolver), preferring the richer
    // entry (client-edge backing > plain, with root fragment > without).
    let mut distinct_map: IndexMap<(StringKey, StringKey, bool), &FoundResolver> = IndexMap::new();
    for r in found {
        let key = (r.parent_type_name, r.field_name, r.is_model_resolver);
        match distinct_map.get_mut(&key) {
            None => {
                distinct_map.insert(key, r);
            }
            Some(existing) if resolver_richness(r) > resolver_richness(existing) => {
                *existing = r;
            }
            _ => {}
        }
    }
    let distinct: Vec<&FoundResolver> = distinct_map.into_values().collect();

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
        } else if let Some(ft) = field_type
            && matches!(ft.inner(), Type::Enum(_))
        {
            // Snapshot consumers (`Foo_Data_parse`) decode enums from wire strings,
            // so enum-returning resolvers convert enum instances via `wireNameOf`.
            enum_to_wire_expr(&call_expr, ft, schema, 0)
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

fn is_non_null_enum(type_ref: &TypeReference<Type>) -> bool {
    matches!(
        type_ref,
        TypeReference::NonNull(inner) if matches!(inner.as_ref(), TypeReference::Named(Type::Enum(_)))
    )
}

fn enum_to_wire_expr(
    expr: &str,
    type_ref: &TypeReference<Type>,
    schema: &SDLSchema,
    depth: usize,
) -> String {
    match type_ref {
        TypeReference::NonNull(inner) => match inner.as_ref() {
            TypeReference::Named(Type::Enum(id)) => {
                let ename = schema.enum_(*id).name.item.lookup();
                format!("({expr}).takeUnless {{ it == {ename}.UNKNOWN__ }}?.let {{ {ename}.wireNameOf(it) }}")
            }
            TypeReference::List(elem) => {
                let item = format!("item{depth}");
                let inner_expr = enum_to_wire_expr(&item, elem, schema, depth + 1);
                let map_fn = if is_non_null_enum(elem) { "mapNotNull" } else { "map" };
                format!("({expr}).{map_fn} {{ {item} -> {inner_expr} }}")
            }
            _ => expr.to_string(),
        },
        TypeReference::Named(Type::Enum(id)) => {
            let ename = schema.enum_(*id).name.item.lookup();
            format!("({expr})?.takeUnless {{ it == {ename}.UNKNOWN__ }}?.let {{ {ename}.wireNameOf(it) }}")
        }
        TypeReference::List(elem) => {
            let item = format!("item{depth}");
            let inner_expr = enum_to_wire_expr(&item, elem, schema, depth + 1);
            let map_fn = if is_non_null_enum(elem) { "mapNotNull" } else { "map" };
            format!("({expr})?.{map_fn} {{ {item} -> {inner_expr} }}")
        }
        _ => expr.to_string(),
    }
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
                format!("({expr}).takeUnless {{ it == {ename}.UNKNOWN__ }}?.let {{ {ename}.wireNameOf(it) }}")
            }
            TypeReference::List(elem) => {
                let item = format!("item{depth}");
                let inner_expr = to_map_expr(&item, elem, schema, depth + 1);
                if inner_expr == item {
                    expr.to_string()
                } else {
                    let map_fn = if is_non_null_enum(elem) { "mapNotNull" } else { "map" };
                    format!("({expr}).{map_fn} {{ {item} -> {inner_expr} }}")
                }
            }
            _ => expr.to_string(),
        },
        TypeReference::Named(t) if is_resolver_object_type(*t, schema) => {
            format!("({expr})?.toMap()")
        }
        TypeReference::Named(Type::Enum(id)) => {
            let ename = schema.enum_(*id).name.item.lookup();
            format!("({expr})?.takeUnless {{ it == {ename}.UNKNOWN__ }}?.let {{ {ename}.wireNameOf(it) }}")
        }
        TypeReference::List(elem) => {
            let item = format!("item{depth}");
            let inner_expr = to_map_expr(&item, elem, schema, depth + 1);
            if inner_expr == item {
                expr.to_string()
            } else {
                let map_fn = if is_non_null_enum(elem) { "mapNotNull" } else { "map" };
                format!("({expr})?.{map_fn} {{ {item} -> {inner_expr} }}")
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
                    scalar_name => {
                        let kt = kotlin_type_non_null(inner, schema, project_config, artifact_name);
                        if kt == "Any" {
                            if strict { format!("{access} ?: {null_err}") } else { access.to_string() }
                        } else {
                            let guidance = quote_kotlin(&format!(
                                "Relay resolver field '{field_label}' of custom scalar '{scalar_name}' (mapped to {kt}) held an undecodable value; register a ScalarCodec for '{scalar_name}' on RelayStore.scalarCodecs"
                            ));
                            if strict {
                                format!("({access} as? {kt}) ?: error({guidance})")
                            } else {
                                format!("{access}?.let {{ rawValue -> (rawValue as? {kt}) ?: error({guidance}) }}")
                            }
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
    use common::FeatureFlag;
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
    use crate::artifact_content::kotlin_content::generate_kotlin_updatable_query;
    use crate::config::Config;
    use crate::config::ProjectConfig;

    fn slice_between<'a>(text: &'a str, start_marker: &str, end_marker: &str) -> &'a str {
        let start = text
            .find(start_marker)
            .unwrap_or_else(|| panic!("missing `{start_marker}` in:\n{text}"));
        let rest = &text[start..];
        let end = rest.find(end_marker).unwrap_or(rest.len());
        &rest[..end]
    }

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
        let feature_flags = FeatureFlags {
            relay_resolver_enable_interface_output_type: FeatureFlag::Enabled,
            ..Default::default()
        };
        let project_config = ProjectConfig {
            name: ProjectName::default(),
            typegen_config: TypegenConfig {
                language: TypegenLanguage::Kotlin,
                kotlin_package: Some("com.example.generated".to_string()),
                kotlin_compose_immutable: compose_immutable,
                ..Default::default()
            },
            feature_flags: Arc::new(feature_flags),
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
        assert!(out.contains("import io.github.palindrom615.relay.runtime.store.RelayResolverRegistry"));
        assert!(out.contains("public fun registerGreetingResolver("));
        assert!(out.contains(
            "resolver: (dep: UserGreeting_user_Data?, args: Map<String, Any?>) -> String?"
        ));
        assert!(out.contains("UserGreeting_user.parseData(raw)"));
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
        let cls = slice_between(
            &out,
            "@androidx.compose.runtime.Immutable\npublic data class ProfileQuery_LocalProfile_ResolverData(",
            "public object ProfileQuery",
        );
        assert!(cls.contains("public val displayName: String? = null,"), "{cls}");
        assert!(cls.contains("public val score: Int? = null,"), "{cls}");
        assert!(!cls.contains("secretNote"), "{cls}");
        assert!(out.contains("public fun registerProfileResolver("));
        assert!(out.contains("public fun registerDisplayNameResolver("));
        assert!(out.contains("public fun registerScoreResolver("));
        assert!(out.contains(
            "dep?.get(\"__relay_model_instance\") as? ProfileQuery_LocalProfile_ResolverData"
        ));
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
        let sf_cls = slice_between(
            &out,
            "public data class EdgeQuery_SavedFilter_ResolverData(",
            "public data class EdgeQuery_User_ResolverData(",
        );
        assert!(sf_cls.contains("public val id: String,"), "{sf_cls}");
        assert!(sf_cls.contains("public val label: String? = null,"), "{sf_cls}");
        assert!(!sf_cls.contains("internalTag"), "{sf_cls}");
        assert!(out.contains("public fun registerSavedFilterModelResolver("));
        assert!(out.contains("public fun registerSavedFilterResolver("));
        assert!(out.contains("mapOf(\"id\" to it.id)"));
        assert!(out.contains("public fun registerBestFriendResolver("));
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
        let cls = slice_between(
            &out,
            "public data class OutputType_user_ClientUser_ResolverData(",
            "public object OutputType_user",
        );
        assert!(cls.contains("public val name: String? = null,"), "{cls}");
        assert!(!cls.contains("unusedField"), "{cls}");
        assert!(out.contains("public fun registerPop_star_nameResolver("));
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
        let cls = slice_between(
            &out,
            "public data class NestedQuery_LocalAddress_ResolverData(",
            "public object NestedQuery",
        );
        assert!(cls.contains("public val city: String? = null,"), "{cls}");
        assert!(!cls.contains("zipCode"), "{cls}");
        assert!(!out.contains("GeoPoint"), "{out}");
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
        assert!(!out.contains("public object User__pop_star_name$normalization"), "{out}");
        assert!(out.contains("public object User__pop_star_name_NormalizationOperation"), "{out}");
        assert!(!out.contains(": RelayVariables<User__pop_star_name_Normalization>"), "{out}");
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
        let cls = slice_between(
            &out,
            "public data class AbstractCard_user_ClientCard_ResolverData(",
            "public object AbstractCard_user",
        );
        assert!(cls.contains("public val __typename: String? = null,"), "{cls}");
        assert!(cls.contains("public val title: String? = null,"), "{cls}");
        assert!(cls.contains("public val imageUrl: String? = null,"), "{cls}");
        assert!(!cls.contains("unusedSecret"), "{cls}");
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
                        statuses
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
                statuses: [ProfileStatus!] @relay_resolver(fragment_name: "LocalProfile____relay_model_instance", import_path: "LocalProfile", inject_fragment_data: "__relay_model_instance", has_output_type: true)
                requiredTitle: String! @relay_resolver(fragment_name: "LocalProfile____relay_model_instance", import_path: "LocalProfile", inject_fragment_data: "__relay_model_instance", has_output_type: true)
            }
            extend type User {
                profile: LocalProfile @relay_resolver(fragment_name: "UserProfile_user", import_path: "Client", has_output_type: true)
            }
        "#;
        let out = render_operation("EnumCondQuery", source, extensions, false);
        let cls = slice_between(
            &out,
            "public data class EnumCondQuery_LocalProfile_ResolverData(",
            "public object EnumCondQuery",
        );
        assert!(cls.contains("ProfileStatus.wireNameOf("), "{cls}");
        assert!(cls.contains("takeUnless { it == ProfileStatus.UNKNOWN__ }"), "{cls}");
        assert!(cls.contains("mapNotNull"), "non-null enum list must use mapNotNull to drop UNKNOWN__:\n{cls}");
        assert!(!cls.contains("put(\"requiredTitle\", requiredTitle)"), "{cls}");
        assert!(cls.contains("as? ProfileStatus"), "{cls}");
        assert!(cls.contains("public val requiredTitle: String? = null,"), "{cls}");
        let reg_status = slice_between(
            &out,
            "public fun registerStatusResolver(",
            "public fun registerStatusesResolver(",
        );
        assert!(reg_status.contains("ProfileStatus.wireNameOf("), "{reg_status}");
        let reg_statuses = slice_between(
            &out,
            "public fun registerStatusesResolver(",
            "public fun registerRequiredTitleResolver(",
        );
        assert!(reg_statuses.contains("mapNotNull"), "non-null enum list register helper must use mapNotNull:\n{reg_statuses}");
    }

    #[test]
    fn union_resolver_type_preserves_selected_concrete_fields() {
        let source = r#"
            fragment TextCard____relay_model_instance on TextCard {
                __relay_model_instance
            }
            fragment PhotoCard____relay_model_instance on PhotoCard {
                __relay_model_instance
            }
            fragment Feed_user on User {
                name
            }
            fragment UnionCard_user on User {
                feedItem {
                    ... on TextCard {
                        body
                    }
                    ... on PhotoCard {
                        url
                    }
                }
            }
        "#;
        let extensions = r#"
            scalar TextCardModel @__RelayCustomScalar(path: "Feed", export_name: "TextCard")
            scalar PhotoCardModel @__RelayCustomScalar(path: "Feed", export_name: "PhotoCard")
            type TextCard @__RelayWeakObject {
                __relay_model_instance: TextCardModel! @relay_resolver(import_path: "Feed", has_output_type: true)
                body: String @relay_resolver(fragment_name: "TextCard____relay_model_instance", import_path: "Feed", inject_fragment_data: "__relay_model_instance", has_output_type: true)
                internalText: String @relay_resolver(fragment_name: "TextCard____relay_model_instance", import_path: "Feed", inject_fragment_data: "__relay_model_instance", has_output_type: true)
            }
            type PhotoCard @__RelayWeakObject {
                __relay_model_instance: PhotoCardModel! @relay_resolver(import_path: "Feed", has_output_type: true)
                url: String @relay_resolver(fragment_name: "PhotoCard____relay_model_instance", import_path: "Feed", inject_fragment_data: "__relay_model_instance", has_output_type: true)
                secretUrl: String @relay_resolver(fragment_name: "PhotoCard____relay_model_instance", import_path: "Feed", inject_fragment_data: "__relay_model_instance", has_output_type: true)
            }
            union FeedCard = TextCard | PhotoCard
            extend type User {
                feedItem: FeedCard @relay_resolver(fragment_name: "Feed_user", import_path: "Feed")
            }
        "#;
        let out = render_fragment("UnionCard_user", source, extensions, false);
        let cls = slice_between(
            &out,
            "public data class UnionCard_user_FeedCard_ResolverData(",
            "public object UnionCard_user",
        );
        assert!(cls.contains("public val __typename: String? = null,"), "{cls}");
        assert!(cls.contains("public val body: String? = null,"), "{cls}");
        assert!(cls.contains("public val url: String? = null,"), "{cls}");
        assert!(!cls.contains("internalText"), "{cls}");
        assert!(!cls.contains("secretUrl"), "{cls}");
    }

    #[test]
    fn concrete_field_type_conflict_falls_back_to_any_and_filters_required_args() {
        let source = r#"
            fragment IntCard____relay_model_instance on IntCard {
                __relay_model_instance
            }
            fragment StrCard____relay_model_instance on StrCard {
                __relay_model_instance
            }
            fragment Card_user on User {
                name
            }
            fragment ConflictCard_user on User {
                item {
                    ... on IntCard {
                        payload
                        computed(req: "x")
                    }
                    ... on StrCard {
                        payload
                    }
                }
            }
        "#;
        let extensions = r#"
            scalar IntCardModel @__RelayCustomScalar(path: "Card", export_name: "IntCard")
            scalar StrCardModel @__RelayCustomScalar(path: "Card", export_name: "StrCard")
            interface BaseCard {
                kind: String
            }
            type IntCard implements BaseCard @__RelayWeakObject {
                __relay_model_instance: IntCardModel! @relay_resolver(import_path: "Card", has_output_type: true)
                kind: String @relay_resolver(fragment_name: "IntCard____relay_model_instance", import_path: "Card", inject_fragment_data: "__relay_model_instance", has_output_type: true)
                payload: Int @relay_resolver(fragment_name: "IntCard____relay_model_instance", import_path: "Card", inject_fragment_data: "__relay_model_instance", has_output_type: true)
                computed(req: String!): String @relay_resolver(fragment_name: "IntCard____relay_model_instance", import_path: "Card", inject_fragment_data: "__relay_model_instance", has_output_type: true)
            }
            type StrCard implements BaseCard @__RelayWeakObject {
                __relay_model_instance: StrCardModel! @relay_resolver(import_path: "Card", has_output_type: true)
                kind: String @relay_resolver(fragment_name: "StrCard____relay_model_instance", import_path: "Card", inject_fragment_data: "__relay_model_instance", has_output_type: true)
                payload: String @relay_resolver(fragment_name: "StrCard____relay_model_instance", import_path: "Card", inject_fragment_data: "__relay_model_instance", has_output_type: true)
            }
            extend type User {
                item: BaseCard @relay_resolver(fragment_name: "Card_user", import_path: "Card")
            }
        "#;
        let out = render_fragment("ConflictCard_user", source, extensions, false);
        let cls = slice_between(
            &out,
            "public data class ConflictCard_user_BaseCard_ResolverData(",
            "public object ConflictCard_user",
        );
        assert!(cls.contains("public val payload: Any? = null,"), "{cls}");
        assert!(!cls.contains("computed"), "{cls}");
        // Required-arg resolver STILL gets its typed register helper taking (dep, args)
        assert!(out.contains("public fun registerComputedResolver("), "{out}");
    }

    #[test]
    fn conditional_merge_stays_nullable_and_supertype_fragment_keeps_non_null() {
        let source = r#"
            fragment LocalProfile____relay_model_instance on LocalProfile {
                __relay_model_instance
            }
            fragment UserProfile_user on User {
                name
            }
            query MergeCondQuery($show: Boolean!) {
                me {
                    first: profile {
                        requiredTitle
                    }
                    second: profile {
                        requiredTitle @include(if: $show)
                    }
                }
            }
        "#;
        let extensions = r#"
            interface HasTitle {
                requiredTitle: String!
            }
            scalar LocalProfileModel @__RelayCustomScalar(path: "LocalProfile", export_name: "LocalProfile")
            type LocalProfile implements HasTitle @__RelayWeakObject {
                __relay_model_instance: LocalProfileModel! @relay_resolver(import_path: "LocalProfile", has_output_type: true)
                requiredTitle: String! @relay_resolver(fragment_name: "LocalProfile____relay_model_instance", import_path: "LocalProfile", inject_fragment_data: "__relay_model_instance", has_output_type: true)
            }
            extend type User {
                profile: LocalProfile @relay_resolver(fragment_name: "UserProfile_user", import_path: "Client", has_output_type: true)
            }
        "#;
        let out = render_operation("MergeCondQuery", source, extensions, false);
        let cls = slice_between(
            &out,
            "public data class MergeCondQuery_LocalProfile_ResolverData(",
            "public object MergeCondQuery",
        );
        assert!(cls.contains("public val requiredTitle: String? = null,"), "{cls}");

        let super_source = r#"
            fragment LocalProfile____relay_model_instance on LocalProfile {
                __relay_model_instance
            }
            fragment UserProfile_user on User {
                name
            }
            fragment BaseTitle on HasTitle {
                requiredTitle
            }
            query SupertypeQuery {
                me {
                    profile {
                        ...BaseTitle
                    }
                }
            }
        "#;
        let super_out = render_operation("SupertypeQuery", super_source, extensions, false);
        let super_cls = slice_between(
            &super_out,
            "public data class SupertypeQuery_LocalProfile_ResolverData(",
            "public object SupertypeQuery",
        );
        assert!(super_cls.contains("public val requiredTitle: String,"), "{super_cls}");
    }

    #[test]
    fn model_context_spread_emits_register_helper_and_unresolved_spread_retains_raw_without_schema_leak() {
        let source = r#"
            fragment LocalProfile____relay_model_instance on LocalProfile {
                __relay_model_instance
            }
            fragment LeafScore on LocalProfile {
                score
            }
            fragment BranchA on LocalProfile {
                ...LeafScore
            }
            fragment BranchB on LocalProfile {
                ...LeafScore
            }
            fragment UserProfile_user on User {
                name
            }
            query DiamondQuery {
                me {
                    profile {
                        myName: displayName
                        ...BranchA
                        ...BranchB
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
        let out = render_operation("DiamondQuery", source, extensions, false);
        assert!(out.contains("public fun registerScoreResolver("), "{out}");
        assert!(!out.contains("secretNote"), "{out}");

        // Unresolved spread (`reader_program = None`): retains `raw` WITHOUT leaking `secretNote`
        let (schema, programs, config, project_config) =
            compile_kotlin(source, extensions, false);
        let mut printer = Printer::with_dedupe(&project_config);
        let op_name =
            graphql_ir::OperationDefinitionName(intern::string_key::Intern::intern("DiamondQuery"));
        let norm = programs.normalization.operation(op_name).unwrap();
        let reader = programs.reader.operation(op_name).unwrap();
        let typegen = programs.typegen.operation(op_name).unwrap();
        let fragment_locations = FragmentLocations::new(programs.reader.fragments());
        let no_prog = String::from_utf8(
            generate_kotlin_operation(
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
                None,
            )
            .unwrap(),
        )
        .unwrap();
        let cls = slice_between(
            &no_prog,
            "public data class DiamondQuery_LocalProfile_ResolverData(",
            "public object DiamondQuery",
        );
        assert!(cls.contains("public val raw: Map<String, Any?> = emptyMap()"), "{cls}");
        assert!(!cls.contains("secretNote"), "{cls}");
    }

    #[test]
    fn custom_scalar_guidance_and_user_id_suffix_fragment_and_updatable_query() {
        let source = r#"
            fragment UserGreeting_user on User {
                name
            }
            fragment User__id on User {
                myGreeting: greeting(prefix: "Hi")
            }
            fragment LocalProfile____relay_model_instance on LocalProfile {
                __relay_model_instance
            }
            query CustomScalarQuery {
                me {
                    profile {
                        updatedAt
                    }
                }
            }
            query UpdatableResolverQuery @updatable {
                me {
                    greeting
                }
            }
        "#;
        let extensions = r#"
            scalar DateTime
            scalar LocalProfileModel @__RelayCustomScalar(path: "LocalProfile", export_name: "LocalProfile")
            type LocalProfile @__RelayWeakObject {
                __relay_model_instance: LocalProfileModel! @relay_resolver(import_path: "LocalProfile", has_output_type: true)
                updatedAt: DateTime @relay_resolver(fragment_name: "LocalProfile____relay_model_instance", import_path: "LocalProfile", inject_fragment_data: "__relay_model_instance", has_output_type: true)
            }
            extend type User {
                greeting(prefix: String): String @relay_resolver(fragment_name: "UserGreeting_user", import_path: "Client", has_output_type: true)
                profile: LocalProfile @relay_resolver(fragment_name: "UserGreeting_user", import_path: "Client", has_output_type: true)
            }
        "#;
        let user_id_out = render_fragment("User__id", source, extensions, false);
        assert!(user_id_out.contains("public fun registerGreetingResolver("), "{user_id_out}");

        let schema = get_test_schema_with_extensions(extensions);
        let source_location = SourceLocationKey::standalone("test.graphql");
        let ast = parse_executable(source, source_location).unwrap();
        let ir = build(&schema, &ast.definitions).unwrap();
        let program = Program::from_definitions(Arc::clone(&schema), ir);
        let mut custom_scalars = indexmap::IndexMap::default();
        custom_scalars.insert(
            common::ScalarName(intern::string_key::Intern::intern("DateTime")),
            relay_config::CustomType::Name(intern::string_key::Intern::intern("kotlin.String")),
        );
        let project_config = ProjectConfig {
            name: ProjectName::default(),
            typegen_config: TypegenConfig {
                language: TypegenLanguage::Kotlin,
                kotlin_package: Some("com.example.generated".to_string()),
                custom_scalar_types: custom_scalars,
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
        .unwrap();
        let config = Config::from_string_for_test(
            r#"{"sources": {"src": "default"}, "projects": {"default": {"schema": "schema.graphql", "language": "kotlin"}}}"#,
        )
        .unwrap();
        let mut printer = Printer::with_dedupe(&project_config);
        let fragment_locations = FragmentLocations::new(programs.reader.fragments());

        let op_name = graphql_ir::OperationDefinitionName(intern::string_key::Intern::intern(
            "CustomScalarQuery",
        ));
        let norm = programs.normalization.operation(op_name).unwrap();
        let reader = programs.reader.operation(op_name).unwrap();
        let typegen = programs.typegen.operation(op_name).unwrap();
        let out = String::from_utf8(
            generate_kotlin_operation(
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
            .unwrap(),
        )
        .unwrap();
        let cls = slice_between(
            &out,
            "public data class CustomScalarQuery_LocalProfile_ResolverData(",
            "public object CustomScalarQuery",
        );
        assert!(cls.contains("ScalarCodec"), "{cls}");

        let upd_name = graphql_ir::OperationDefinitionName(intern::string_key::Intern::intern(
            "UpdatableResolverQuery",
        ));
        let upd_reader = programs.reader.operation(upd_name).unwrap();
        let upd_typegen = programs.typegen.operation(upd_name).unwrap();
        let upd_out = String::from_utf8(
            generate_kotlin_updatable_query(
                &config,
                &project_config,
                &mut printer,
                &schema,
                upd_reader,
                upd_typegen,
                "hash123",
                false,
                &fragment_locations,
                Some(&programs.reader),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(upd_out.contains("public fun registerGreetingResolver("), "{upd_out}");
    }
}
