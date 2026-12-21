/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Kotlin printer for the typegen AST (fork-only language, used by
//! jetpack-compose-relay).
//!
//! The typegen AST is JS-shaped: anonymous exact objects, string-literal
//! unions for enums, discriminated object unions for abstract types, and
//! `$`-suffixed export names (`Foo$data`, `Foo$variables`, `Foo$key`).
//! This printer maps that onto idiomatic Kotlin declarations with the
//! same runtime contracts the jetpack-compose-relay compiler adapter
//! generates, so fork artifacts are drop-in replacements:
//!
//! - exact/inexact objects become `data class`es; nested anonymous objects
//!   are hoisted into named declarations (`Parent_Prop`)
//! - unions of objects become a `sealed interface` with one `data class`
//!   variant per branch (`As<Typename>`, plus `Unknown` for `%other` and
//!   as the parse fallback when no `%other` branch exists)
//! - unions of string literals become `enum class`es with an `UNKNOWN__`
//!   entry for `%future added value`, a `safeValueOf` helper, and a
//!   `wireNameOf` helper (entries renamed for Kotlin, e.g. `name_`, map
//!   back to their wire value; `UNKNOWN__` is never sent on the wire)
//! - `Nullable` becomes `T?`, `ReadOnlyArray` becomes `List<T>`
//! - export names are sanitized: `Foo$data` -> `Foo_Data`,
//!   `Foo$variables` -> `Foo_Variables`, `Foo$key` -> `Foo_Key`
//! - the operation wrapper type (`{variables, response}`) is not emitted;
//!   the artifact object carries the request node instead
//! - fragment spreads (`$fragmentSpreads`): the property is dropped and
//!   replaced by `override val __id: DataID` +
//!   `override val __fragments: Map<String, Map<String, Any?>>`. A class
//!   can implement only one `<Frag>_Key` directly (each `_Key` extends
//!   `FragmentRef<TData>` with a different `TData`, and Kotlin rejects
//!   inconsistent supertype type arguments), so — exactly like the
//!   adapter — the first spread is implemented directly and every
//!   additional spread becomes a `<Frag>_ref: <Frag>_Key` property.
//! - every generated object/sealed type gets a top-level
//!   `<Name>_parse(raw: Map<String, Any?>): <Name>` converting a reader
//!   snapshot map: adapter-style null errors naming the field, `Number`
//!   -> `Int`/`Double`, enums via `safeValueOf`, nested objects via
//!   their `_parse`, sealed dispatch on `__typename` (with distinctive
//!   key fallback and the `Unknown` variant), `RelayResult<T>` wrapping
//!   for `@catch(to: RESULT)` (a reader-produced `RelayResult` is
//!   unwrapped/re-wrapped, a plain value is wrapped in `Ok`, a parse
//!   failure becomes `Err`), fragment-spread `__id`/`__fragments`
//!   extraction with the adapter's "pass a reader snapshot" error, and
//!   custom-scalar casts with the adapter's `ScalarCodec` guidance.
//! - `Foo_Variables` implements `RelayVariables<Foo>` with
//!   `toVariablesMap()`; input object types get a `toVariablesMap()`
//!   member. Enums convert by wire name (`UNKNOWN__` becomes null and
//!   is omitted), nested inputs/lists convert recursively, and null
//!   values are omitted rather than sent as explicit nulls (mirroring
//!   the adapter: an unset nullable must not override server defaults).
//!
//! Known gaps (documented, not silent):
//! - mixed scalar unions and JS-only AST nodes (`PropertyType`,
//!   `ReturnTypeOf*`, `Local3DPayload`) degrade to `Any?` and parse as
//!   pass-through.
//! - the typegen AST does not record whether a fragment spread was
//!   conditional (`@include`/`@skip`), so spread refs are non-null and
//!   `_parse` errors when a spread is absent from `__fragments`; the
//!   adapter, which walks reader selections, emits nullable refs for
//!   conditional spreads. Conditional *fields* are optional properties
//!   and parse as null when absent, as in the adapter.
//! - Relay Resolver `ResolverData` classes and `register<Field>Resolver`
//!   helpers are not generated: the typegen AST carries resolver return
//!   types only as opaque identifiers / model-type aliases, without the
//!   per-artifact selected-field shape the adapter derives from reader
//!   selections + schema. Resolver implementations are registered
//!   manually against the runtime registry; model types alias to
//!   `Map<String, Any?>` in `RelaySchemaTypes.kt`.
//! - a plural fragment's `$data` is a `List<...>` typealias; its
//!   `_parse(raw)` wraps the single snapshot map in a one-element list
//!   (the runtime `parseData` contract is map-shaped).

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Result as FmtResult;
use std::fmt::Write;

use intern::Lookup;
use intern::string_key::StringKey;

use crate::writer::AST;
use crate::writer::Prop;
use crate::writer::Writer;

const KOTLIN_KEYWORDS: &[&str] = &[
    "as",
    "break",
    "class",
    "continue",
    "do",
    "else",
    "false",
    "for",
    "fun",
    "if",
    "in",
    "interface",
    "is",
    "null",
    "object",
    "package",
    "return",
    "super",
    "this",
    "throw",
    "true",
    "try",
    "typealias",
    "typeof",
    "val",
    "var",
    "when",
    "while",
];

/// Mapped custom-scalar Kotlin types whose wire form is the value
/// itself; other mapped types encode via `toString()` in variables
/// maps (mirroring the adapter's `SCALAR_IDENTITY_TYPES`).
const SCALAR_IDENTITY_TYPES: &[&str] = &[
    "String",
    "kotlin.String",
    "Int",
    "kotlin.Int",
    "java.lang.Integer",
    "Long",
    "kotlin.Long",
    "java.lang.Long",
    "Double",
    "kotlin.Double",
    "java.lang.Double",
    "Float",
    "kotlin.Float",
    "java.lang.Float",
    "Boolean",
    "kotlin.Boolean",
    "java.lang.Boolean",
];

/// `Foo$data` -> `Foo_Data`, `$fragmentSpreads` -> `__fragmentSpreads`.
pub fn sanitize_kotlin_name(name: &str) -> String {
    match name {
        "$fragmentSpreads" => return "__fragmentSpreads".to_string(),
        "$updatableFragmentSpreads" => return "__updatableFragmentSpreads".to_string(),
        "$fragmentType" => return "__fragmentType".to_string(),
        "$data" => return "__data".to_string(),
        _ => {}
    }
    let mut out = String::with_capacity(name.len());
    let mut capitalize_next = false;
    for c in name.chars() {
        if c == '$' {
            out.push('_');
            capitalize_next = true;
        } else if capitalize_next {
            out.extend(c.to_uppercase());
            capitalize_next = false;
        } else {
            out.push(c);
        }
    }
    out
}

fn escape_keyword(name: &str) -> String {
    if KOTLIN_KEYWORDS.contains(&name) {
        format!("`{name}`")
    } else {
        name.to_string()
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Kotlin string literal for generated code.
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '$' => out.push_str("\\$"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Fallback enum entry name, avoiding collision with a schema value
/// literally named `UNKNOWN__` (mirrors the adapter).
pub fn unknown_enum_fallback(values: &[String]) -> String {
    let mut candidate = "UNKNOWN__".to_string();
    while values.iter().any(|v| v == &candidate) {
        candidate.push('_');
    }
    candidate
}

/// Schema/config facts the JS-shaped AST does not carry: which
/// identifiers are enums vs input objects vs mapped custom scalars.
#[derive(Clone, Default)]
pub struct KotlinContext {
    pub enum_names: HashSet<String>,
    pub input_names: HashSet<String>,
    /// Enum name -> fallback entry name (`UNKNOWN__` unless colliding).
    pub enum_fallbacks: HashMap<String, String>,
    /// Mapped Kotlin type (as it appears in `AST::RawType`) -> GraphQL
    /// scalar name, for `ScalarCodec` error messages / wire encoding.
    pub custom_scalars: HashMap<String, String>,
    /// Annotate generated data classes `@androidx.compose.runtime.Immutable`.
    pub compose_immutable: bool,
}

/// What a declaration is for; drives `RelayVariables`/`toVariablesMap`
/// members and `_parse` generation.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Role {
    Data,
    Input,
    /// Operation/fragment object name for `RelayVariables<Op>`.
    Variables(String),
}

impl Role {
    /// Role for hoisted nested declarations.
    fn nested(&self) -> Role {
        match self {
            Role::Data => Role::Data,
            Role::Input | Role::Variables(_) => Role::Input,
        }
    }
}

#[derive(Clone)]
struct PropInfo {
    /// Original GraphQL/response key.
    key: String,
    /// Sanitized Kotlin property name.
    name: String,
    value: AST,
    optional: bool,
    is_var: bool,
}

/// Sealed-interface facts a variant class must line up with.
#[derive(Default, Clone)]
struct CommonInfo {
    /// Property names declared on the interface (need `override`).
    keys: HashSet<String>,
    /// Interface-rendered type per common property.
    rendered: HashMap<String, String>,
    /// Hoisted-declaration suggested name per common property.
    suggested: HashMap<String, String>,
    /// Fragment whose `_Key` the interface implements directly.
    interface_key: Option<String>,
    /// (fragment, property name) ref props declared on the interface.
    common_ref_props: Vec<(String, String)>,
    /// Interface declares `toVariablesMap()` (input sealed types).
    declares_to_variables_map: bool,
}

pub struct KotlinPrinter {
    result: String,
    /// Hoisted nested declarations waiting to be emitted, in order.
    pending: Vec<(String, AST, Role)>,
    /// Declaration name -> rendered AST fingerprint, for dedupe/collisions.
    declared: HashMap<String, String>,
    anonymous_counter: usize,
    context: KotlinContext,
}

impl Default for KotlinPrinter {
    fn default() -> Self {
        Self::new()
    }
}

impl KotlinPrinter {
    pub fn new() -> Self {
        Self::with_context(KotlinContext::default())
    }

    pub fn with_context(context: KotlinContext) -> Self {
        Self {
            result: String::new(),
            pending: Vec::new(),
            declared: HashMap::new(),
            anonymous_counter: 0,
            context,
        }
    }

    fn immutable_annotation(&self) -> &'static str {
        if self.context.compose_immutable {
            "@androidx.compose.runtime.Immutable\n"
        } else {
            ""
        }
    }

    /// Register a hoisted declaration; returns the (possibly suffixed) name
    /// to reference it by. Identical re-registrations dedupe.
    fn declare(&mut self, suggested: &str, ast: &AST, role: &Role) -> String {
        let fingerprint = format!("{ast:?}|{role:?}");
        let mut name = sanitize_kotlin_name(suggested);
        let mut suffix = 2;
        loop {
            match self.declared.get(&name) {
                None => {
                    self.declared.insert(name.clone(), fingerprint);
                    self.pending.push((name.clone(), ast.clone(), role.clone()));
                    return name;
                }
                Some(existing) if *existing == fingerprint => return name,
                Some(_) => {
                    name = format!("{}_{}", sanitize_kotlin_name(suggested), suffix);
                    suffix += 1;
                }
            }
        }
    }

    fn flush_pending(&mut self) -> FmtResult {
        while !self.pending.is_empty() {
            let pending = std::mem::take(&mut self.pending);
            for (name, ast, role) in pending {
                self.write_declaration(&name, &ast, &role)?;
            }
        }
        Ok(())
    }

    /// Render an AST as a Kotlin type reference. `suggested_name` names
    /// hoisted declarations for anonymous objects/unions.
    fn render_type(&mut self, ast: &AST, suggested_name: &str, role: &Role) -> String {
        match ast {
            AST::Any | AST::Mixed => "Any?".to_string(),
            AST::Empty => "Nothing".to_string(),
            AST::String | AST::StringLiteral(_) | AST::OtherTypename => "String".to_string(),
            AST::Number => "Double".to_string(),
            AST::Boolean => "Boolean".to_string(),
            AST::Identifier(identifier) => sanitize_kotlin_name(identifier.lookup()),
            AST::RawType(raw) => match raw.lookup() {
                "void" | "undefined" | "null" => "Any?".to_string(),
                "true" | "false" => "Boolean".to_string(),
                other => sanitize_kotlin_name(other),
            },
            AST::ReadOnlyArray(of_type) => {
                let inner = self.render_type(of_type, &format!("{suggested_name}Item"), role);
                format!("List<{inner}>")
            }
            AST::Nullable(of_type) => {
                let inner = self.render_type(of_type, suggested_name, role);
                if inner.ends_with('?') {
                    inner
                } else {
                    format!("{inner}?")
                }
            }
            AST::NonNullable(of_type) => {
                // Any/Mixed stay Any?: snapshot values may legitimately
                // be null and _parse passes them through.
                if matches!(
                    **of_type,
                    AST::Any
                        | AST::Mixed
                        | AST::ReturnTypeOfFunctionWithName(_)
                        | AST::ReturnTypeOfMethodCall(_, _)
                        | AST::PropertyType { .. }
                        | AST::Local3DPayload(_, _)
                        | AST::AssertFunctionType(_)
                ) {
                    return "Any?".to_string();
                }
                let inner = self.render_type(of_type, suggested_name, role);
                inner.trim_end_matches('?').to_string()
            }
            AST::ExactObject(_) | AST::InexactObject(_) => {
                self.declare(suggested_name, ast, &role.nested())
            }
            AST::Union(members) => self.render_union(members, suggested_name, role),
            AST::Callable(return_type) => {
                let inner = self.render_type(return_type, suggested_name, role);
                format!("() -> {inner}")
            }
            AST::FragmentReference(_) => "Set<String>".to_string(),
            AST::FragmentReferenceType(fragment) => {
                format!("{}_Key", sanitize_kotlin_name(fragment.lookup()))
            }
            AST::GenericType { outer, inner } => {
                let outer = match outer.lookup() {
                    // @catch(to: RESULT) in the Kotlin runtime.
                    "Result" => "RelayResult".to_string(),
                    other => sanitize_kotlin_name(other),
                };
                // Typegen emits Result<T, E>; the Kotlin runtime's
                // RelayResult carries only T.
                let inner = if outer == "RelayResult" && inner.len() > 1 {
                    &inner[..1]
                } else {
                    inner
                };
                let inners: Vec<String> = inner
                    .iter()
                    .map(|t| self.render_type(t, suggested_name, role))
                    .collect();
                format!("{outer}<{}>", inners.join(", "))
            }
            AST::Local3DPayload(_, _)
            | AST::ReturnTypeOfFunctionWithName(_)
            | AST::ReturnTypeOfMethodCall(_, _)
            | AST::AssertFunctionType(_)
            | AST::PropertyType { .. } => "Any?".to_string(),
        }
    }

    fn render_union(&mut self, members: &[AST], suggested_name: &str, role: &Role) -> String {
        // `T | null | undefined` collapses to `T?`.
        let non_null: Vec<&AST> = members
            .iter()
            .filter(|m| !matches!(m, AST::RawType(raw) if matches!(raw.lookup(), "null" | "undefined" | "void")))
            .collect();
        if non_null.len() < members.len() {
            if non_null.len() == 1 {
                let inner = self.render_type(non_null[0], suggested_name, role);
                return if inner.ends_with('?') {
                    inner
                } else {
                    format!("{inner}?")
                };
            }
            let union = AST::Union(crate::writer::SortedASTList::new(
                non_null.into_iter().cloned().collect(),
            ));
            let inner = self.render_union_inner(&union, suggested_name, role);
            return if inner.ends_with('?') {
                inner
            } else {
                format!("{inner}?")
            };
        }
        self.render_union_inner(
            &AST::Union(crate::writer::SortedASTList::new(members.to_vec())),
            suggested_name,
            role,
        )
    }

    fn render_union_inner(&mut self, ast: &AST, suggested_name: &str, role: &Role) -> String {
        let AST::Union(members) = ast else {
            return self.render_type(ast, suggested_name, role);
        };
        let all_string_literals = members
            .iter()
            .all(|m| matches!(m, AST::StringLiteral(_) | AST::OtherTypename));
        let all_objects = members
            .iter()
            .all(|m| matches!(m, AST::ExactObject(_) | AST::InexactObject(_)));
        if all_string_literals || all_objects {
            self.declare(suggested_name, ast, &role.nested())
        } else if members.len() == 1 {
            self.render_type(&members[0], suggested_name, role)
        } else {
            // Mixed scalar union: no faithful Kotlin type; degrade loudly
            // in docs, silently here (Any? accepts every branch).
            "Any?".to_string()
        }
    }

    fn write_declaration(&mut self, name: &str, ast: &AST, role: &Role) -> FmtResult {
        match ast {
            AST::ExactObject(object) => {
                self.write_data_class(name, object, role, None, &CommonInfo::default())
            }
            AST::InexactObject(object) => {
                self.write_data_class(name, object, role, None, &CommonInfo::default())
            }
            AST::Union(members) => {
                let all_string_literals = members
                    .iter()
                    .all(|m| matches!(m, AST::StringLiteral(_) | AST::OtherTypename));
                if all_string_literals {
                    self.write_enum(name, members)
                } else {
                    self.write_sealed(name, members, role)
                }
            }
            other => {
                let suggested = format!("{name}Value");
                let rendered = self.render_type(other, &suggested, role);
                writeln!(self.result, "public typealias {name} = {rendered}")?;
                writeln!(self.result)?;
                // Wrapper typealiases ($data as RelayResult<...>, plural
                // List<...>, nullable object) still get a _parse so the
                // artifact object's parseData can delegate uniformly.
                if matches!(role, Role::Data | Role::Input) && Self::is_parseable_wrapper(other) {
                    let expr = if let AST::ReadOnlyArray(inner) = other {
                        // Plural fragment: parseData receives one snapshot
                        // map; wrap it (see module docs).
                        let inner_expr = self.parse_expr(
                            inner,
                            "raw",
                            name,
                            &format!("{suggested}Item"),
                            role,
                            true,
                            0,
                        );
                        format!("listOf({inner_expr})")
                    } else {
                        self.parse_expr(other, "raw", name, &suggested, role, true, 0)
                    };
                    writeln!(self.result, "@Suppress(\"UNCHECKED_CAST\")")?;
                    writeln!(
                        self.result,
                        "public fun {name}_parse(raw: Map<String, Any?>): {name} = {expr}"
                    )?;
                    writeln!(self.result)?;
                }
                self.flush_pending()
            }
        }
    }

    fn is_parseable_wrapper(ast: &AST) -> bool {
        match ast {
            AST::Nullable(inner) | AST::NonNullable(inner) | AST::ReadOnlyArray(inner) => {
                Self::is_parseable_wrapper(inner)
            }
            AST::ExactObject(_) | AST::InexactObject(_) | AST::GenericType { .. } => true,
            AST::Union(members) => members.iter().all(|m| {
                matches!(
                    m,
                    AST::ExactObject(_)
                        | AST::InexactObject(_)
                        | AST::StringLiteral(_)
                        | AST::OtherTypename
                )
            }),
            AST::Identifier(_) => true,
            _ => false,
        }
    }

    fn write_enum(&mut self, name: &str, members: &[AST]) -> FmtResult {
        let wires: Vec<String> = members
            .iter()
            .filter_map(|member| match member {
                AST::StringLiteral(literal) => {
                    let wire = literal.lookup();
                    if wire == "%future added value" {
                        None
                    } else {
                        Some(wire.to_string())
                    }
                }
                _ => None,
            })
            .collect();
        let fallback = unknown_enum_fallback(&wires);
        // (entry display name, wire value, is fallback)
        let mut entries: Vec<(String, String, bool)> = Vec::new();
        for wire in &wires {
            // Values named name/ordinal/entries cannot be Kotlin enum
            // entries; they gain trailing underscores and map back via
            // safeValueOf/wireNameOf (adapter parity).
            let mut entry = wire.clone();
            if matches!(entry.as_str(), "name" | "ordinal" | "entries") {
                entry.push('_');
                while wires.iter().any(|w| w == &entry) {
                    entry.push('_');
                }
            }
            while entry == fallback || entries.iter().any(|(e, _, _)| e == &entry) {
                entry.push('_');
            }
            entries.push((entry, wire.clone(), false));
        }
        entries.push((fallback.clone(), fallback.clone(), true));
        writeln!(self.result, "public enum class {name} {{")?;
        for (entry, _, _) in &entries {
            writeln!(self.result, "    {},", escape_keyword(entry))?;
        }
        writeln!(self.result, "    ;")?;
        writeln!(self.result, "    public companion object {{")?;
        writeln!(
            self.result,
            "        public fun safeValueOf(raw: String?): {name} = when (raw) {{"
        )?;
        for (entry, wire, is_fallback) in &entries {
            if !is_fallback {
                writeln!(
                    self.result,
                    "            {} -> {}",
                    quote(wire),
                    escape_keyword(entry)
                )?;
            }
        }
        writeln!(self.result, "            else -> {fallback}")?;
        writeln!(self.result, "        }}")?;
        writeln!(self.result)?;
        writeln!(
            self.result,
            "        public fun wireNameOf(value: {name}): String = when (value) {{"
        )?;
        for (entry, wire, _) in &entries {
            writeln!(
                self.result,
                "            {} -> {}",
                escape_keyword(entry),
                quote(wire)
            )?;
        }
        writeln!(self.result, "        }}")?;
        writeln!(self.result, "    }}")?;
        writeln!(self.result, "}}")?;
        writeln!(self.result)
    }

    /// Props of an object AST, dropping JS masking markers.
    fn object_props(props: &[Prop]) -> Vec<PropInfo> {
        let mut out = Vec::new();
        for prop in props {
            match prop {
                Prop::KeyValuePair(kvp) => {
                    // `$fragmentType` / `$data` are JS masking markers;
                    // the `<Fragment>_Key` interface carries that role.
                    if matches!(kvp.key.lookup(), "$fragmentType" | "$data") {
                        continue;
                    }
                    out.push(PropInfo {
                        key: kvp.key.lookup().to_string(),
                        name: sanitize_kotlin_name(kvp.key.lookup()),
                        value: kvp.value.clone(),
                        optional: kvp.optional,
                        is_var: false,
                    });
                }
                Prop::GetterSetterPair(pair) => {
                    out.push(PropInfo {
                        key: pair.key.lookup().to_string(),
                        name: sanitize_kotlin_name(pair.key.lookup()),
                        value: pair.getter_return_value.clone(),
                        optional: false,
                        is_var: true,
                    });
                }
                Prop::Spread(_) => {}
            }
        }
        out
    }

    /// Fragment names from a `$fragmentSpreads` prop value, if any.
    fn spread_names(props: &[PropInfo]) -> Vec<String> {
        let mut names = Vec::new();
        for prop in props {
            if matches!(
                prop.key.as_str(),
                "$fragmentSpreads" | "$updatableFragmentSpreads"
            ) && let AST::FragmentReference(refs) = &prop.value
            {
                for r in refs.iter() {
                    let name = r.lookup().to_string();
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
        }
        names
    }

    fn write_data_class(
        &mut self,
        name: &str,
        props: &[Prop],
        role: &Role,
        supertype: Option<&str>,
        common: &CommonInfo,
    ) -> FmtResult {
        let all_props = Self::object_props(props);
        let spreads = if matches!(role, Role::Data) {
            Self::spread_names(&all_props)
        } else {
            Vec::new()
        };
        let props: Vec<PropInfo> = all_props
            .into_iter()
            .filter(|p| {
                spreads.is_empty()
                    || !matches!(
                        p.key.as_str(),
                        "$fragmentSpreads" | "$updatableFragmentSpreads"
                    )
            })
            .collect();

        // Direct _Key implementation: the sealed interface's key wins;
        // otherwise the first spread. Remaining spreads become ref props.
        let direct_key: Option<String> = if spreads.is_empty() {
            None
        } else if let Some(interface_key) = &common.interface_key {
            // Interface already implements it; class must not repeat a
            // different _Key (inconsistent FragmentRef type arguments).
            let _ = interface_key;
            None
        } else {
            spreads.first().cloned()
        };
        let implemented_key = common.interface_key.clone().or_else(|| direct_key.clone());
        let mut used_names: HashSet<String> = props.iter().map(|p| p.name.clone()).collect();
        let mut ref_props: Vec<(String, String, bool)> = Vec::new(); // (fragment, prop, override)
        for spread in &spreads {
            if Some(spread) == implemented_key.as_ref() {
                continue;
            }
            if let Some((_, prop_name)) = common
                .common_ref_props
                .iter()
                .find(|(frag, _)| frag == spread)
            {
                ref_props.push((spread.clone(), prop_name.clone(), true));
                used_names.insert(prop_name.clone());
                continue;
            }
            let base = format!("{}_ref", sanitize_kotlin_name(spread));
            let mut candidate = base.clone();
            let mut n = 2;
            while !used_names.insert(candidate.clone()) {
                candidate = format!("{base}_{n}");
                n += 1;
            }
            ref_props.push((spread.clone(), candidate, false));
        }

        let mut supertypes: Vec<String> = Vec::new();
        if let Some(parent) = supertype {
            supertypes.push(parent.to_string());
        }
        if let Some(key) = &direct_key {
            supertypes.push(format!("{}_Key", sanitize_kotlin_name(key)));
        }
        if let Role::Variables(op) = role {
            supertypes.push(format!("RelayVariables<{op}>"));
        }
        let supertype_suffix = if supertypes.is_empty() {
            String::new()
        } else {
            format!(" : {}", supertypes.join(", "))
        };

        let has_id_prop = props.iter().any(|p| p.name == "__id");
        let has_fragments_prop = props.iter().any(|p| p.name == "__fragments");
        let spread_list = spreads.join(", ");

        let mut prop_lines: Vec<String> = Vec::new();
        let mut parse_args: Vec<String> = Vec::new();
        let mut convert_entries: Vec<String> = Vec::new();
        let mut has_callable = false;

        for prop in &props {
            let suggested = common
                .suggested
                .get(&prop.name)
                .cloned()
                .unwrap_or_else(|| format!("{name}_{}", capitalize(&prop.name)));
            let override_kw = if common.keys.contains(&prop.name) {
                "override "
            } else {
                ""
            };
            let val_var = if prop.is_var { "var" } else { "val" };
            if matches!(prop.value, AST::Callable(_))
                || matches!(&prop.value, AST::Nullable(inner) if matches!(**inner, AST::Callable(_)))
            {
                has_callable = true;
            }
            // Discriminated-union branch: literal __typename with default.
            if prop.name == "__typename"
                && let AST::StringLiteral(literal) = &prop.value
            {
                prop_lines.push(format!(
                    "    public {override_kw}val __typename: String = {},",
                    quote(literal.lookup())
                ));
                parse_args.push(format!(
                    "__typename = (raw[\"__typename\"] as? String) ?: {}",
                    quote(literal.lookup())
                ));
                continue;
            }
            // Existing __id/__fragments props double as the FragmentRef
            // members when spreads are present.
            if !spreads.is_empty() && prop.name == "__id" {
                prop_lines.push("    public override val __id: DataID,".to_string());
                parse_args.push(format!(
                    "__id = (raw[\"__id\"] as? String) ?: error({})",
                    quote(&format!(
                        "Relay fragment spread(s) {spread_list} selected but __id is missing in parseData input; pass a reader snapshot (useFragment/useLazyLoadQuery data), not a raw GraphQL response"
                    ))
                ));
                continue;
            }
            if !spreads.is_empty() && prop.name == "__fragments" {
                prop_lines.push(
                    "    public override val __fragments: Map<String, Map<String, Any?>>,"
                        .to_string(),
                );
                parse_args.push(format!(
                    "__fragments = (raw[\"__fragments\"] as? Map<String, Map<String, Any?>>) ?: error({})",
                    quote(&format!(
                        "Relay fragment spread(s) {spread_list} selected but __fragments is missing in parseData input; pass a reader snapshot, not a raw GraphQL response"
                    ))
                ));
                continue;
            }
            let mut rendered = common
                .rendered
                .get(&prop.name)
                .cloned()
                .unwrap_or_else(|| self.render_type(&prop.value, &suggested, role));
            let mut default = "";
            if prop.optional {
                if !rendered.ends_with('?') {
                    rendered = format!("{rendered}?");
                }
                default = " = null";
            }
            prop_lines.push(format!(
                "    public {override_kw}{val_var} {}: {rendered}{default},",
                escape_keyword(&prop.name)
            ));
            // Parse argument.
            let access = format!("raw[{}]", quote(&prop.key));
            let expr = if prop.optional
                && matches!(&prop.value, AST::GenericType { outer, .. } if outer.lookup() == "Result")
            {
                // @catch + conditional: absent key is null, present key
                // (even null) goes through RelayResult wrapping.
                let inner =
                    self.parse_expr(&prop.value, &access, &prop.key, &suggested, role, true, 0);
                format!(
                    "if (raw.containsKey({})) {inner} else null",
                    quote(&prop.key)
                )
            } else if prop.optional && !matches!(prop.value, AST::Nullable(_)) {
                let nullable = AST::Nullable(Box::new(prop.value.clone()));
                self.parse_expr(&nullable, &access, &prop.key, &suggested, role, true, 0)
            } else {
                self.parse_expr(&prop.value, &access, &prop.key, &suggested, role, true, 0)
            };
            parse_args.push(format!("{} = {expr}", escape_keyword(&prop.name)));
            // Variables-map conversion entry.
            if matches!(role, Role::Input | Role::Variables(_)) {
                let (converted, result_nullable) = self.convert_expr(
                    &prop.value,
                    &escape_keyword(&prop.name),
                    prop.optional || matches!(prop.value, AST::Nullable(_)),
                    &suggested,
                    0,
                );
                if result_nullable {
                    convert_entries.push(format!(
                        "        ({converted})?.let {{ put({}, it) }}",
                        quote(&prop.key)
                    ));
                } else {
                    convert_entries.push(format!("        put({}, {converted})", quote(&prop.key)));
                }
            }
        }

        for (fragment, prop_name, is_override) in &ref_props {
            let override_kw = if *is_override { "override " } else { "" };
            prop_lines.push(format!(
                "    public {override_kw}val {}: {}_Key,",
                escape_keyword(prop_name),
                sanitize_kotlin_name(fragment)
            ));
            parse_args.push(format!(
                "{} = {}",
                escape_keyword(prop_name),
                Self::ref_prop_parse_expr(fragment, "raw")
            ));
        }
        if !spreads.is_empty() && !has_id_prop {
            prop_lines.push("    public override val __id: DataID,".to_string());
            parse_args.push(format!(
                "__id = (raw[\"__id\"] as? String) ?: error({})",
                quote(&format!(
                    "Relay fragment spread(s) {spread_list} selected but __id is missing in parseData input; pass a reader snapshot (useFragment/useLazyLoadQuery data), not a raw GraphQL response"
                ))
            ));
        }
        if !spreads.is_empty() && !has_fragments_prop {
            prop_lines.push(
                "    public override val __fragments: Map<String, Map<String, Any?>>,".to_string(),
            );
            parse_args.push(format!(
                "__fragments = (raw[\"__fragments\"] as? Map<String, Map<String, Any?>>) ?: error({})",
                quote(&format!(
                    "Relay fragment spread(s) {spread_list} selected but __fragments is missing in parseData input; pass a reader snapshot, not a raw GraphQL response"
                ))
            ));
        }

        // Class body: toVariablesMap for variables/input types.
        let body: Option<String> = match role {
            Role::Variables(_) | Role::Input => {
                let override_kw =
                    if matches!(role, Role::Variables(_)) || common.declares_to_variables_map {
                        "override "
                    } else {
                        ""
                    };
                if convert_entries.is_empty() {
                    Some(format!(
                        "    public {override_kw}fun toVariablesMap(): Map<String, Any?> = emptyMap()\n"
                    ))
                } else {
                    let mut body = format!(
                        "    public {override_kw}fun toVariablesMap(): Map<String, Any?> = buildMap {{\n"
                    );
                    for entry in &convert_entries {
                        body.push_str(entry);
                        body.push('\n');
                    }
                    body.push_str("    }\n");
                    Some(body)
                }
            }
            Role::Data => None,
        };

        write!(self.result, "{}", self.immutable_annotation())?;
        if prop_lines.is_empty() {
            match &body {
                Some(body) => {
                    writeln!(self.result, "public class {name}{supertype_suffix} {{")?;
                    write!(self.result, "{body}")?;
                    writeln!(self.result, "}}")?;
                }
                None => writeln!(self.result, "public class {name}{supertype_suffix}")?,
            }
        } else {
            writeln!(self.result, "public data class {name}(")?;
            for line in &prop_lines {
                writeln!(self.result, "{line}")?;
            }
            match &body {
                Some(body) => {
                    writeln!(self.result, "){supertype_suffix} {{")?;
                    write!(self.result, "{body}")?;
                    writeln!(self.result, "}}")?;
                }
                None => writeln!(self.result, "){supertype_suffix}")?,
            }
        }
        writeln!(self.result)?;

        // _parse function for data/input object types.
        if matches!(role, Role::Data | Role::Input) && !has_callable {
            writeln!(self.result, "@Suppress(\"UNCHECKED_CAST\")")?;
            if parse_args.is_empty() {
                writeln!(
                    self.result,
                    "public fun {name}_parse(raw: Map<String, Any?>): {name} = {name}()"
                )?;
            } else {
                writeln!(
                    self.result,
                    "public fun {name}_parse(raw: Map<String, Any?>): {name} = {name}("
                )?;
                for arg in &parse_args {
                    writeln!(self.result, "    {arg},")?;
                }
                writeln!(self.result, ")")?;
            }
            writeln!(self.result)?;
        }
        self.flush_pending()
    }

    /// Adapter-style ref-prop parse expression for a non-direct spread.
    fn ref_prop_parse_expr(fragment: &str, raw_var: &str) -> String {
        let key_type = format!("{}_Key", sanitize_kotlin_name(fragment));
        format!(
            "if (({raw_var}[\"__fragments\"] as? Map<String, Map<String, Any?>>)?.containsKey({}) == true) \
             object : {key_type} {{ \
             override val __id: DataID = ({raw_var}[\"__id\"] as? String) ?: error({}); \
             override val __fragments: Map<String, Map<String, Any?>> = ({raw_var}[\"__fragments\"] as? Map<String, Map<String, Any?>>) ?: emptyMap() }} \
             else error({})",
            quote(fragment),
            quote(&format!(
                "Relay fragment spread '{fragment}' is present but __id is missing in parseData input"
            )),
            quote(&format!(
                "Relay fragment spread '{fragment}' selected but missing in parseData input; pass a reader snapshot, not a raw GraphQL response"
            )),
        )
    }

    fn write_sealed(&mut self, name: &str, members: &[AST], role: &Role) -> FmtResult {
        // Branch prop sets.
        let branches: Vec<Vec<PropInfo>> = members
            .iter()
            .map(|m| match m {
                AST::ExactObject(object) => Self::object_props(object),
                AST::InexactObject(object) => Self::object_props(object),
                _ => Vec::new(),
            })
            .collect();
        let branch_spreads: Vec<Vec<String>> = branches
            .iter()
            .map(|props| {
                if matches!(role, Role::Data) {
                    Self::spread_names(props)
                } else {
                    Vec::new()
                }
            })
            .collect();
        // Common spreads: present in every branch.
        let common_spreads: Vec<String> = match branch_spreads.first() {
            Some(first) => first
                .iter()
                .filter(|s| branch_spreads.iter().all(|b| b.contains(s)))
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        let interface_key = common_spreads.first().cloned();
        // Common properties: same name, AST, and optionality in every
        // branch (__typename literals differ per branch by design).
        let mut common = CommonInfo {
            interface_key: interface_key.clone(),
            declares_to_variables_map: matches!(role, Role::Input),
            ..Default::default()
        };
        let mut common_props: Vec<PropInfo> = Vec::new();
        if let Some(first) = branches.first() {
            for prop in first {
                if matches!(
                    prop.key.as_str(),
                    "$fragmentSpreads" | "$updatableFragmentSpreads"
                ) {
                    continue;
                }
                let in_all = branches.iter().all(|branch| {
                    branch.iter().any(|p| {
                        p.name == prop.name
                            && p.optional == prop.optional
                            && (p.value == prop.value
                                || (prop.name == "__typename"
                                    && matches!(
                                        p.value,
                                        AST::StringLiteral(_) | AST::OtherTypename | AST::String
                                    )))
                    })
                });
                if in_all {
                    common_props.push(prop.clone());
                }
            }
        }
        for prop in &common_props {
            let suggested = format!("{name}_{}", capitalize(&prop.name));
            let rendered = if prop.name == "__typename" {
                "String".to_string()
            } else {
                self.render_type(&prop.value, &suggested, role)
            };
            common.keys.insert(prop.name.clone());
            common.rendered.insert(prop.name.clone(), rendered);
            common.suggested.insert(prop.name.clone(), suggested);
        }
        // Common ref props (common spreads beyond the interface key).
        {
            let mut used: HashSet<String> = common_props.iter().map(|p| p.name.clone()).collect();
            for spread in common_spreads.iter().skip(1) {
                let base = format!("{}_ref", sanitize_kotlin_name(spread));
                let mut candidate = base.clone();
                let mut n = 2;
                while !used.insert(candidate.clone()) {
                    candidate = format!("{base}_{n}");
                    n += 1;
                }
                common.common_ref_props.push((spread.clone(), candidate));
            }
        }

        // Sealed interface.
        write!(self.result, "{}", self.immutable_annotation())?;
        let interface_suffix = match &interface_key {
            Some(key) => format!(" : {}_Key", sanitize_kotlin_name(key)),
            None => String::new(),
        };
        writeln!(
            self.result,
            "public sealed interface {name}{interface_suffix} {{"
        )?;
        for prop in &common_props {
            let mut rendered = common.rendered[&prop.name].clone();
            if prop.optional && !rendered.ends_with('?') {
                rendered = format!("{rendered}?");
            }
            writeln!(
                self.result,
                "    public val {}: {rendered}",
                escape_keyword(&prop.name)
            )?;
        }
        for (fragment, prop_name) in &common.common_ref_props {
            writeln!(
                self.result,
                "    public val {}: {}_Key",
                escape_keyword(prop_name),
                sanitize_kotlin_name(fragment)
            )?;
        }
        if !common_spreads.is_empty() {
            writeln!(self.result, "    public override val __id: DataID")?;
            writeln!(
                self.result,
                "    public override val __fragments: Map<String, Map<String, Any?>>"
            )?;
        }
        if matches!(role, Role::Input) {
            writeln!(
                self.result,
                "    public fun toVariablesMap(): Map<String, Any?>"
            )?;
        }
        writeln!(self.result, "}}")?;
        writeln!(self.result)?;
        self.flush_pending()?;

        // Variants.
        struct BranchInfo {
            variant_name: String,
            typename: Option<String>,
            is_other: bool,
            distinctive_keys: Vec<String>,
        }
        let mut branch_infos: Vec<BranchInfo> = Vec::new();
        for (index, member) in members.iter().enumerate() {
            let props = match member {
                AST::ExactObject(object) => &object[..],
                AST::InexactObject(object) => &object[..],
                _ => continue,
            };
            let (typename, is_other) = Self::object_props(props)
                .into_iter()
                .find_map(|prop| {
                    if prop.key == "__typename" {
                        match &prop.value {
                            AST::StringLiteral(literal) => {
                                Some((Some(literal.lookup().to_string()), false))
                            }
                            AST::OtherTypename => Some((None, true)),
                            _ => None,
                        }
                    } else {
                        None
                    }
                })
                .unwrap_or((None, false));
            let variant_name = if is_other {
                format!("{name}_Unknown")
            } else if let Some(t) = &typename {
                format!("{name}_As{}", sanitize_kotlin_name(t))
            } else {
                format!("{name}_Variant{}", index + 1)
            };
            // Distinctive keys: in this branch only, not common.
            let other_keys: HashSet<String> = branches
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != index)
                .flat_map(|(_, b)| b.iter().map(|p| p.key.clone()))
                .collect();
            let distinctive_keys: Vec<String> = branches[index]
                .iter()
                .map(|p| p.key.clone())
                .filter(|k| {
                    !k.starts_with('$')
                        && k != "__typename"
                        && !common.keys.contains(&sanitize_kotlin_name(k))
                        && !other_keys.contains(k)
                })
                .collect();
            self.declared
                .insert(variant_name.clone(), format!("{member:?}|{role:?}"));
            self.write_data_class(&variant_name, props, role, Some(name), &common)?;
            branch_infos.push(BranchInfo {
                variant_name,
                typename,
                is_other,
                distinctive_keys,
            });
        }

        // Unknown fallback variant when the union has no %other branch
        // (single-branch unions dispatch straight to the branch).
        let concrete: Vec<&BranchInfo> = branch_infos.iter().filter(|b| !b.is_other).collect();
        let has_other = branch_infos.iter().any(|b| b.is_other);
        let mut unknown_name: Option<String> = None;
        if !has_other && concrete.len() > 1 {
            let unknown = format!("{name}_Unknown");
            // Synthetic props: common props + common spreads (+ a plain
            // __typename for data types so the concrete type is kept).
            let mut synthetic: Vec<Prop> = Vec::new();
            let mut has_typename = false;
            for prop in &common_props {
                if prop.name == "__typename" {
                    has_typename = true;
                }
                synthetic.push(Prop::KeyValuePair(crate::writer::KeyValuePairProp {
                    key: prop.key.as_str().intern_key(),
                    optional: prop.optional,
                    read_only: true,
                    value: if prop.name == "__typename" {
                        AST::String
                    } else {
                        prop.value.clone()
                    },
                }));
            }
            if matches!(role, Role::Data) && !has_typename {
                synthetic.push(Prop::KeyValuePair(crate::writer::KeyValuePairProp {
                    key: "__typename".intern_key(),
                    optional: false,
                    read_only: true,
                    value: AST::String,
                }));
            }
            if !common_spreads.is_empty() {
                synthetic.push(Prop::KeyValuePair(crate::writer::KeyValuePairProp {
                    key: "$fragmentSpreads".intern_key(),
                    optional: false,
                    read_only: true,
                    value: AST::FragmentReference(crate::writer::SortedStringKeyList::new(
                        common_spreads
                            .iter()
                            .map(|s| s.as_str().intern_key())
                            .collect(),
                    )),
                }));
            }
            self.declared
                .insert(unknown.clone(), format!("unknown|{name}"));
            self.write_data_class(&unknown, &synthetic, role, Some(name), &common)?;
            unknown_name = Some(unknown);
        } else if has_other {
            unknown_name = branch_infos
                .iter()
                .find(|b| b.is_other)
                .map(|b| b.variant_name.clone());
        }

        // Sealed _parse dispatch.
        if matches!(role, Role::Data | Role::Input) {
            writeln!(self.result, "@Suppress(\"UNCHECKED_CAST\")")?;
            if concrete.len() == 1 && !has_other {
                writeln!(
                    self.result,
                    "public fun {name}_parse(raw: Map<String, Any?>): {name} = {}_parse(raw)",
                    concrete[0].variant_name
                )?;
            } else {
                writeln!(
                    self.result,
                    "public fun {name}_parse(raw: Map<String, Any?>): {name} = when {{"
                )?;
                for branch in &branch_infos {
                    if branch.is_other {
                        continue;
                    }
                    let condition = if let Some(typename) = &branch.typename {
                        if branch.distinctive_keys.is_empty() {
                            format!("raw[\"__typename\"] == {}", quote(typename))
                        } else {
                            let presence = branch
                                .distinctive_keys
                                .iter()
                                .map(|k| format!("raw.containsKey({})", quote(k)))
                                .collect::<Vec<_>>()
                                .join(" || ");
                            format!(
                                "raw[\"__typename\"] == {} || (raw[\"__typename\"] == null && ({presence}))",
                                quote(typename)
                            )
                        }
                    } else if !branch.distinctive_keys.is_empty() {
                        branch
                            .distinctive_keys
                            .iter()
                            .map(|k| format!("raw.containsKey({})", quote(k)))
                            .collect::<Vec<_>>()
                            .join(" || ")
                    } else {
                        "false".to_string()
                    };
                    writeln!(
                        self.result,
                        "    {condition} -> {}_parse(raw)",
                        branch.variant_name
                    )?;
                }
                match &unknown_name {
                    Some(unknown) => {
                        writeln!(self.result, "    else -> {unknown}_parse(raw)")?;
                    }
                    None => {
                        writeln!(
                            self.result,
                            "    else -> error({})",
                            quote(&format!(
                                "Relay polymorphic data for {name} has unknown __typename: ${{raw[\"__typename\"]}}"
                            ))
                        )?;
                    }
                }
                writeln!(self.result, "}}")?;
            }
            writeln!(self.result)?;
        }
        self.flush_pending()
    }

    /// Parse expression converting an `Any?` access expression to the
    /// Kotlin type `render_type(ast)` produces. `strict` = the value
    /// must be present (non-null position): adapter-style errors naming
    /// `label`. Nullable positions cast with `as?` and stay null.
    #[allow(clippy::too_many_arguments)]
    fn parse_expr(
        &mut self,
        ast: &AST,
        access: &str,
        label: &str,
        suggested: &str,
        role: &Role,
        strict: bool,
        depth: usize,
    ) -> String {
        let null_error = format!(
            "error({})",
            quote(&format!("Relay field '{label}' was null"))
        );
        match ast {
            AST::Nullable(inner) => {
                self.parse_expr(inner, access, label, suggested, role, false, depth)
            }
            AST::NonNullable(inner) => {
                self.parse_expr(inner, access, label, suggested, role, true, depth)
            }
            AST::Any | AST::Mixed => access.to_string(),
            AST::Empty => format!(
                "error({})",
                quote(&format!("Relay field '{label}' has type Nothing"))
            ),
            AST::String | AST::OtherTypename => {
                if strict {
                    format!("({access} as? String) ?: {null_error}")
                } else {
                    format!("{access} as? String")
                }
            }
            AST::StringLiteral(literal) => {
                if strict {
                    format!("({access} as? String) ?: {}", quote(literal.lookup()))
                } else {
                    format!("{access} as? String")
                }
            }
            AST::Number => {
                if strict {
                    format!("({access} as? Number)?.toDouble() ?: {null_error}")
                } else {
                    format!("({access} as? Number)?.toDouble()")
                }
            }
            AST::Boolean => {
                if strict {
                    format!("({access} as? Boolean) ?: {null_error}")
                } else {
                    format!("{access} as? Boolean")
                }
            }
            AST::RawType(raw) => self.parse_raw_type(raw.lookup(), access, label, strict),
            AST::Identifier(identifier) => {
                self.parse_identifier(identifier.lookup(), access, label, strict)
            }
            AST::ReadOnlyArray(inner) => {
                let item = format!("item{depth}");
                let inner_expr = self.parse_expr(
                    inner,
                    &item,
                    label,
                    &format!("{suggested}Item"),
                    role,
                    true,
                    depth + 1,
                );
                let mapped = format!("({access} as? List<*>)?.map {{ {item} -> {inner_expr} }}");
                if strict {
                    format!("({mapped}) ?: {null_error}")
                } else {
                    mapped
                }
            }
            AST::ExactObject(_) | AST::InexactObject(_) => {
                let type_name = self.declare(suggested, ast, &role.nested());
                let single =
                    format!("({access} as? Map<String, Any?>)?.let {{ {type_name}_parse(it) }}");
                if strict {
                    format!("({single}) ?: {null_error}")
                } else {
                    single
                }
            }
            AST::Union(members) => {
                // Mirror render_union's null collapsing.
                let non_null: Vec<&AST> = members
                    .iter()
                    .filter(|m| {
                        !matches!(m, AST::RawType(raw) if matches!(raw.lookup(), "null" | "undefined" | "void"))
                    })
                    .collect();
                if non_null.len() < members.len() {
                    if non_null.len() == 1 {
                        return self.parse_expr(
                            non_null[0],
                            access,
                            label,
                            suggested,
                            role,
                            false,
                            depth,
                        );
                    }
                    let union = AST::Union(crate::writer::SortedASTList::new(
                        non_null.into_iter().cloned().collect(),
                    ));
                    return self.parse_expr(&union, access, label, suggested, role, false, depth);
                }
                let all_string_literals = members
                    .iter()
                    .all(|m| matches!(m, AST::StringLiteral(_) | AST::OtherTypename));
                let all_objects = members
                    .iter()
                    .all(|m| matches!(m, AST::ExactObject(_) | AST::InexactObject(_)));
                if all_string_literals {
                    let type_name = self.declare(suggested, ast, &role.nested());
                    if strict {
                        format!(
                            "({access} as? String)?.let {{ {type_name}.safeValueOf(it) }} ?: {null_error}"
                        )
                    } else {
                        format!("({access} as? String)?.let {{ {type_name}.safeValueOf(it) }}")
                    }
                } else if all_objects {
                    let type_name = self.declare(suggested, ast, &role.nested());
                    let single = format!(
                        "({access} as? Map<String, Any?>)?.let {{ {type_name}_parse(it) }}"
                    );
                    if strict {
                        format!("({single}) ?: {null_error}")
                    } else {
                        single
                    }
                } else if members.len() == 1 {
                    self.parse_expr(&members[0], access, label, suggested, role, strict, depth)
                } else {
                    // Mixed union degraded to Any?: pass through.
                    access.to_string()
                }
            }
            AST::FragmentReference(_) => {
                // Only reachable outside a data class prop (dropped
                // there); degrade to the rendered Set<String>.
                if strict {
                    format!("({access} as? Set<String>) ?: emptySet()")
                } else {
                    format!("{access} as? Set<String>")
                }
            }
            AST::FragmentReferenceType(fragment) => {
                let fragment = fragment.lookup();
                let key_type = format!("{}_Key", sanitize_kotlin_name(fragment));
                let object_expr = format!(
                    "object : {key_type} {{ override val __id: DataID = (it[\"__id\"] as? String) ?: error({}); override val __fragments: Map<String, Map<String, Any?>> = (it[\"__fragments\"] as? Map<String, Map<String, Any?>>) ?: error({}) }}",
                    quote(&format!(
                        "Relay fragment spread '{fragment}' selected but __id is missing in parseData input; pass a reader snapshot, not a raw GraphQL response"
                    )),
                    quote(&format!(
                        "Relay fragment spread '{fragment}' selected but __fragments is missing in parseData input; pass a reader snapshot, not a raw GraphQL response"
                    )),
                );
                let single = format!("({access} as? Map<String, Any?>)?.let {{ {object_expr} }}");
                if strict {
                    format!("({single}) ?: {null_error}")
                } else {
                    single
                }
            }
            AST::GenericType { outer, inner } => {
                if outer.lookup() == "Result" && !inner.is_empty() {
                    // @catch(to: RESULT): unwrap a reader-produced
                    // RelayResult, wrap a plain value, convert parse
                    // failures to Err (adapter semantics).
                    let inner_expr =
                        self.parse_expr(&inner[0], access, label, suggested, role, true, depth);
                    let inner_from_result = self.parse_expr(
                        &inner[0],
                        "result.value",
                        label,
                        suggested,
                        role,
                        true,
                        depth,
                    );
                    let wrapped = format!(
                        "({access} as? RelayResult<*>)?.let {{ result -> when (result) {{ is RelayResult.Ok -> RelayResult.Ok({inner_from_result}); is RelayResult.Err -> result }} }} ?: runCatching {{ RelayResult.Ok({inner_expr}) }}.getOrElse {{ RelayResult.Err(listOf(it)) }}"
                    );
                    if strict {
                        wrapped
                    } else {
                        format!("if ({access} == null) null else {wrapped}")
                    }
                } else {
                    let rendered = self.render_type(ast, suggested, role);
                    if strict {
                        format!("({access} as? {rendered}) ?: {null_error}")
                    } else {
                        format!("{access} as? {rendered}")
                    }
                }
            }
            AST::Callable(_) => {
                let rendered = self.render_type(ast, suggested, role);
                format!("{access} as? ({rendered})")
            }
            AST::Local3DPayload(_, _)
            | AST::ReturnTypeOfFunctionWithName(_)
            | AST::ReturnTypeOfMethodCall(_, _)
            | AST::AssertFunctionType(_)
            | AST::PropertyType { .. } => access.to_string(),
        }
    }

    fn parse_raw_type(&mut self, raw: &str, access: &str, label: &str, strict: bool) -> String {
        let null_error = format!(
            "error({})",
            quote(&format!("Relay field '{label}' was null"))
        );
        match raw {
            "void" | "undefined" | "null" | "Any?" | "Any" => access.to_string(),
            "true" | "false" | "Boolean" | "kotlin.Boolean" => {
                if strict {
                    format!("({access} as? Boolean) ?: {null_error}")
                } else {
                    format!("{access} as? Boolean")
                }
            }
            "Int" | "kotlin.Int" | "java.lang.Integer" => {
                if strict {
                    format!("({access} as? Number)?.toInt() ?: {null_error}")
                } else {
                    format!("({access} as? Number)?.toInt()")
                }
            }
            "Double" | "kotlin.Double" | "java.lang.Double" => {
                if strict {
                    format!("({access} as? Number)?.toDouble() ?: {null_error}")
                } else {
                    format!("({access} as? Number)?.toDouble()")
                }
            }
            "Long" | "kotlin.Long" | "java.lang.Long" => {
                if strict {
                    format!("({access} as? Number)?.toLong() ?: {null_error}")
                } else {
                    format!("({access} as? Number)?.toLong()")
                }
            }
            "Float" | "kotlin.Float" | "java.lang.Float" => {
                if strict {
                    format!("({access} as? Number)?.toFloat() ?: {null_error}")
                } else {
                    format!("({access} as? Number)?.toFloat()")
                }
            }
            "String" | "kotlin.String" if !self.context.custom_scalars.contains_key(raw) => {
                if strict {
                    format!("({access} as? String) ?: {null_error}")
                } else {
                    format!("{access} as? String")
                }
            }
            other => {
                // Mapped custom scalar (or other raw Kotlin type): cast,
                // with the adapter's ScalarCodec guidance on failure.
                let scalar = self
                    .context
                    .custom_scalars
                    .get(other)
                    .cloned()
                    .unwrap_or_else(|| other.to_string());
                let guidance = format!(
                    "Relay field of custom scalar '{scalar}' (mapped to {other}) held an undecodable value; register a ScalarCodec for '{scalar}' on RelayStore.scalarCodecs so it is decoded before parseData"
                );
                if strict {
                    format!("({access} as? {other}) ?: error({})", quote(&guidance))
                } else {
                    format!(
                        "{access}?.let {{ rawValue -> (rawValue as? {other}) ?: error({}) }}",
                        quote(&guidance)
                    )
                }
            }
        }
    }

    fn parse_identifier(
        &mut self,
        identifier: &str,
        access: &str,
        label: &str,
        strict: bool,
    ) -> String {
        let null_error = format!(
            "error({})",
            quote(&format!("Relay field '{label}' was null"))
        );
        let sanitized = sanitize_kotlin_name(identifier);
        if self.context.enum_names.contains(identifier) {
            if strict {
                format!(
                    "({access} as? String)?.let {{ {sanitized}.safeValueOf(it) }} ?: {null_error}"
                )
            } else {
                format!("({access} as? String)?.let {{ {sanitized}.safeValueOf(it) }}")
            }
        } else if self.context.input_names.contains(identifier)
            || sanitized.ends_with("_Data")
            || sanitized.ends_with("_RawResponse")
        {
            let single =
                format!("({access} as? Map<String, Any?>)?.let {{ {sanitized}_parse(it) }}");
            if strict {
                format!("({single}) ?: {null_error}")
            } else {
                single
            }
        } else if let Some(fragment) = sanitized
            .strip_suffix("_Key")
            .or_else(|| sanitized.strip_suffix("_FragmentType"))
        {
            let object_expr = format!(
                "object : {fragment}_Key {{ override val __id: DataID = (it[\"__id\"] as? String) ?: error({}); override val __fragments: Map<String, Map<String, Any?>> = (it[\"__fragments\"] as? Map<String, Map<String, Any?>>) ?: emptyMap() }}",
                quote(&format!(
                    "Relay fragment spread '{fragment}' selected but __id is missing in parseData input; pass a reader snapshot, not a raw GraphQL response"
                )),
            );
            let single = format!("({access} as? Map<String, Any?>)?.let {{ {object_expr} }}");
            if strict {
                format!("({single}) ?: {null_error}")
            } else {
                single
            }
        } else if sanitized.ends_with("_ResolverData") {
            let single = format!(
                "({access} as? {sanitized}) ?: ({access} as? Map<String, Any?>)?.let {{ {sanitized}.fromMap(it) }}"
            );
            if strict {
                format!("({single}) ?: {null_error}")
            } else {
                single
            }
        } else {
            // ScalarCodec guidance (adapter parity).
            let guidance = format!(
                "Relay field of custom scalar '{identifier}' (mapped to {sanitized}) held an undecodable value; register a ScalarCodec for '{identifier}' on RelayStore.scalarCodecs so it is decoded before parseData"
            );
            if strict {
                format!("({access} as? {sanitized}) ?: error({})", quote(&guidance))
            } else {
                format!(
                    "{access}?.let {{ rawValue -> (rawValue as? {sanitized}) ?: error({}) }}",
                    quote(&guidance)
                )
            }
        }
    }

    /// Variables-map conversion expression. Returns the expression and
    /// whether its result is nullable (nulls are omitted by callers).
    fn convert_expr(
        &mut self,
        ast: &AST,
        access: &str,
        nullable: bool,
        suggested: &str,
        depth: usize,
    ) -> (String, bool) {
        match ast {
            AST::Nullable(inner) => {
                // Inner conversion handles the safe call itself.
                self.convert_expr(inner, access, true, suggested, depth)
            }
            AST::NonNullable(inner) => self.convert_expr(inner, access, false, suggested, depth),
            AST::ReadOnlyArray(inner) => {
                let item = format!("item{depth}");
                let (inner_expr, _) = self.convert_expr(
                    inner,
                    &item,
                    matches!(**inner, AST::Nullable(_)),
                    &format!("{suggested}Item"),
                    depth + 1,
                );
                if nullable {
                    (format!("{access}?.map {{ {item} -> {inner_expr} }}"), true)
                } else {
                    (format!("{access}.map {{ {item} -> {inner_expr} }}"), false)
                }
            }
            AST::Identifier(identifier) => {
                let identifier = identifier.lookup();
                let sanitized = sanitize_kotlin_name(identifier);
                if self.context.enum_names.contains(identifier) {
                    let fallback = self
                        .context
                        .enum_fallbacks
                        .get(identifier)
                        .cloned()
                        .unwrap_or_else(|| "UNKNOWN__".to_string());
                    // UNKNOWN__ is not a valid wire value: becomes null
                    // and is omitted (adapter parity).
                    if nullable {
                        (
                            format!(
                                "{access}?.takeUnless {{ it == {sanitized}.{fallback} }}?.let {{ {sanitized}.wireNameOf(it) }}"
                            ),
                            true,
                        )
                    } else {
                        (
                            format!(
                                "{access}.takeUnless {{ it == {sanitized}.{fallback} }}?.let {{ {sanitized}.wireNameOf(it) }}"
                            ),
                            true,
                        )
                    }
                } else if self.context.input_names.contains(identifier) {
                    if nullable {
                        (format!("{access}?.toVariablesMap()"), true)
                    } else {
                        (format!("{access}.toVariablesMap()"), false)
                    }
                } else {
                    (access.to_string(), nullable)
                }
            }
            AST::ExactObject(_) | AST::InexactObject(_) => {
                // Hoisted nested input class carries toVariablesMap().
                let _type_name = self.declare(suggested, ast, &Role::Input);
                if nullable {
                    (format!("{access}?.toVariablesMap()"), true)
                } else {
                    (format!("{access}.toVariablesMap()"), false)
                }
            }
            AST::Union(members) => {
                let non_null: Vec<&AST> = members
                    .iter()
                    .filter(|m| {
                        !matches!(m, AST::RawType(raw) if matches!(raw.lookup(), "null" | "undefined" | "void"))
                    })
                    .collect();
                if non_null.len() < members.len() && non_null.len() == 1 {
                    return self.convert_expr(non_null[0], access, true, suggested, depth);
                }
                let all_string_literals = members
                    .iter()
                    .all(|m| matches!(m, AST::StringLiteral(_) | AST::OtherTypename));
                let all_objects = members
                    .iter()
                    .all(|m| matches!(m, AST::ExactObject(_) | AST::InexactObject(_)));
                if all_string_literals {
                    let type_name = self.declare(suggested, ast, &Role::Input);
                    let wires: Vec<String> = members
                        .iter()
                        .filter_map(|m| match m {
                            AST::StringLiteral(literal)
                                if literal.lookup() != "%future added value" =>
                            {
                                Some(literal.lookup().to_string())
                            }
                            _ => None,
                        })
                        .collect();
                    let fallback = unknown_enum_fallback(&wires);
                    if nullable {
                        (
                            format!(
                                "{access}?.takeUnless {{ it == {type_name}.{fallback} }}?.let {{ {type_name}.wireNameOf(it) }}"
                            ),
                            true,
                        )
                    } else {
                        (
                            format!(
                                "{access}.takeUnless {{ it == {type_name}.{fallback} }}?.let {{ {type_name}.wireNameOf(it) }}"
                            ),
                            true,
                        )
                    }
                } else if all_objects {
                    // @oneOf input sealed type.
                    let _type_name = self.declare(suggested, ast, &Role::Input);
                    if nullable {
                        (format!("{access}?.toVariablesMap()"), true)
                    } else {
                        (format!("{access}.toVariablesMap()"), false)
                    }
                } else {
                    (access.to_string(), nullable)
                }
            }
            AST::RawType(raw) => {
                let raw = raw.lookup();
                if self.context.custom_scalars.contains_key(raw)
                    && !SCALAR_IDENTITY_TYPES.contains(&raw)
                {
                    // Mapped custom scalar: wire form is toString()
                    // (adapter parity).
                    if nullable {
                        (format!("{access}?.toString()"), true)
                    } else {
                        (format!("{access}.toString()"), false)
                    }
                } else {
                    (access.to_string(), nullable)
                }
            }
            _ => (access.to_string(), nullable),
        }
    }
}

/// Interning helper for synthetic props (Unknown variant).
trait InternKey {
    fn intern_key(&self) -> StringKey;
}

impl InternKey for str {
    fn intern_key(&self) -> StringKey {
        use intern::string_key::Intern;
        self.intern()
    }
}

impl Write for KotlinPrinter {
    fn write_str(&mut self, s: &str) -> FmtResult {
        self.result.write_str(s)
    }
}

impl Writer for KotlinPrinter {
    fn into_string(self: Box<Self>) -> String {
        self.result
    }

    fn get_runtime_fragment_import(&self) -> &'static str {
        "FragmentRefs"
    }

    fn write(&mut self, ast: &AST) -> FmtResult {
        // Resolver type assertions are JS type-level checks; no Kotlin
        // equivalent in v1.
        if matches!(ast, AST::AssertFunctionType(_)) {
            return Ok(());
        }
        self.anonymous_counter += 1;
        let suggested = format!("Anonymous{}", self.anonymous_counter);
        let rendered = self.render_type(ast, &suggested, &Role::Data);
        write!(self.result, "{rendered}")?;
        self.flush_pending()
    }

    fn write_type_assertion(&mut self, _name: &str, _ast: &AST) -> FmtResult {
        // Provided-variables / resolver assertions are JS type-level checks
        // with no Kotlin equivalent in v1.
        Ok(())
    }

    fn write_export_type(&mut self, name: &str, ast: &AST) -> FmtResult {
        // Operation wrapper `{variables, response, rawResponse?}` (and
        // `$normalization` split-operation wrappers): not emitted for
        // Kotlin; the artifact object carries the node and `*_Data` /
        // `*_Variables` are the public types.
        if (!name.contains('$') || name.ends_with("$normalization"))
            && let AST::ExactObject(object) = ast
        {
            let object_props = Self::object_props(object);
            let keys: Vec<&str> = object_props.iter().map(|p| p.key.as_str()).collect();
            if keys.contains(&"variables") && keys.contains(&"response") {
                return Ok(());
            }
        }
        // Fragment key: `Foo$key` -> interface, matching the Kotlin
        // runtime's FragmentRef shape.
        if let Some(fragment) = name.strip_suffix("$key") {
            let fragment = sanitize_kotlin_name(fragment);
            let plural = matches!(ast, AST::ReadOnlyArray(_));
            writeln!(
                self.result,
                "public interface {fragment}_Key : FragmentRef<{fragment}_Data>"
            )?;
            if plural {
                writeln!(
                    self.result,
                    "public typealias {fragment}_Keys = List<{fragment}_Key>"
                )?;
            }
            writeln!(self.result)?;
            return Ok(());
        }
        let decl_name = sanitize_kotlin_name(name);
        let role = if let Some(op) = name.strip_suffix("$variables") {
            if op.ends_with("$normalization") {
                Role::Input
            } else {
                Role::Variables(sanitize_kotlin_name(op))
            }
        } else if self.context.input_names.contains(name) {
            Role::Input
        } else {
            Role::Data
        };
        self.declared
            .insert(decl_name.clone(), format!("{ast:?}|{role:?}"));
        self.write_declaration(&decl_name, ast, &role)
    }

    fn write_import_module_default(&mut self, _name: &str, _from: &str) -> FmtResult {
        // Resolver module imports are JS paths; Kotlin resolvers are
        // registered against the runtime registry at integration time.
        Ok(())
    }

    fn write_import_module_named(
        &mut self,
        _name: &str,
        _import_as: Option<&str>,
        _from: &str,
    ) -> FmtResult {
        Ok(())
    }

    fn write_import_type(&mut self, _types: &[&str], _from: &str) -> FmtResult {
        // All generated types live in one package (kotlinPackage), and
        // custom scalars are configured as fully-qualified Kotlin types,
        // so there is nothing to import here. The artifact header emits
        // the runtime imports.
        Ok(())
    }

    fn write_import_fragment_type(&mut self, _types: &[&str], _from: &str) -> FmtResult {
        Ok(())
    }

    fn write_export_fragment_type(&mut self, name: &str) -> FmtResult {
        // `Foo$fragmentType` -> typealias to the fragment key type.
        if let Some(fragment) = name.strip_suffix("$fragmentType") {
            let fragment = sanitize_kotlin_name(fragment);
            writeln!(
                self.result,
                "public typealias {fragment}_FragmentType = {fragment}_Key"
            )?;
            writeln!(self.result)?;
        }
        Ok(())
    }

    fn write_export_fragment_types(
        &mut self,
        _fragment_type_name_1: &str,
        _fragment_type_name_2: &str,
    ) -> FmtResult {
        Ok(())
    }

    fn write_any_type_definition(&mut self, name: &str) -> FmtResult {
        // Sibling-artifact types (refetch query variables, pagination
        // edges) live in the same package; aliasing them to Any? here
        // would redeclare the real type.
        if name.contains('$') {
            return Ok(());
        }
        let decl_name = sanitize_kotlin_name(name);
        if self.declared.contains_key(&decl_name) {
            return Ok(());
        }
        self.declared.insert(decl_name.clone(), "any".to_string());
        writeln!(self.result, "public typealias {decl_name} = Any?")?;
        writeln!(self.result)
    }
}

#[cfg(test)]
mod tests {
    use intern::string_key::Intern;

    use super::*;
    use crate::writer::ExactObject;
    use crate::writer::KeyValuePairProp;
    use crate::writer::SortedASTList;
    use crate::writer::SortedStringKeyList;
    use crate::writer::StringLiteral;

    fn prop(key: &str, value: AST) -> Prop {
        Prop::KeyValuePair(KeyValuePairProp {
            key: key.intern(),
            optional: false,
            read_only: true,
            value,
        })
    }

    fn print_export(name: &str, ast: &AST) -> String {
        print_export_with(name, ast, KotlinContext::default())
    }

    fn print_export_with(name: &str, ast: &AST, context: KotlinContext) -> String {
        let mut printer = Box::new(KotlinPrinter::with_context(context));
        printer.write_export_type(name, ast).unwrap();
        printer.into_string()
    }

    #[test]
    fn data_class_with_nested_object_and_nullable_list() {
        let ast = AST::ExactObject(ExactObject::new(vec![
            prop("id", AST::String),
            prop(
                "viewer",
                AST::Nullable(Box::new(AST::ExactObject(ExactObject::new(vec![
                    prop("name", AST::String),
                    prop(
                        "posts",
                        AST::ReadOnlyArray(Box::new(AST::Nullable(Box::new(AST::String)))),
                    ),
                ])))),
            ),
        ]));
        let out = print_export("FooQuery$data", &ast);
        assert!(out.contains("public data class FooQuery_Data("), "{out}");
        assert!(out.contains("public val id: String,"), "{out}");
        assert!(
            out.contains("public val viewer: FooQuery_Data_Viewer?,"),
            "{out}"
        );
        assert!(
            out.contains("public data class FooQuery_Data_Viewer("),
            "{out}"
        );
        assert!(out.contains("public val posts: List<String?>,"), "{out}");
        // Parse functions with adapter-style errors.
        assert!(
            out.contains("public fun FooQuery_Data_parse(raw: Map<String, Any?>): FooQuery_Data"),
            "{out}"
        );
        assert!(
            out.contains("id = (raw[\"id\"] as? String) ?: error(\"Relay field 'id' was null\")"),
            "{out}"
        );
        assert!(out.contains("FooQuery_Data_Viewer_parse(it)"), "{out}");
    }

    #[test]
    fn enum_union_becomes_enum_class() {
        let ast = AST::Union(SortedASTList::new(vec![
            AST::StringLiteral(StringLiteral("ADMIN".intern())),
            AST::StringLiteral(StringLiteral("USER".intern())),
            AST::StringLiteral(StringLiteral("name".intern())),
            AST::StringLiteral(StringLiteral("%future added value".intern())),
        ]));
        let out = print_export("Role", &ast);
        assert!(out.contains("public enum class Role {"), "{out}");
        assert!(out.contains("UNKNOWN__,"), "{out}");
        assert!(out.contains("name_,"), "{out}");
        assert!(out.contains("fun safeValueOf(raw: String?): Role"), "{out}");
        assert!(out.contains("\"name\" -> name_"), "{out}");
        assert!(out.contains("fun wireNameOf(value: Role): String"), "{out}");
        assert!(out.contains("name_ -> \"name\""), "{out}");
    }

    #[test]
    fn object_union_becomes_sealed_interface() {
        let branch = |typename: &str, extra: &str| {
            AST::ExactObject(ExactObject::new(vec![
                prop(
                    "__typename",
                    AST::StringLiteral(StringLiteral(typename.intern())),
                ),
                prop("id", AST::String),
                prop(extra, AST::String),
            ]))
        };
        let ast = AST::Union(SortedASTList::new(vec![
            branch("User", "name"),
            branch("Org", "title"),
        ]));
        let out = print_export("Node_Data", &ast);
        assert!(out.contains("public sealed interface Node_Data {"), "{out}");
        assert!(out.contains("public val __typename: String"), "{out}");
        assert!(out.contains("Node_Data_AsUser("), "{out}");
        assert!(
            out.contains("override val __typename: String = \"User\""),
            "{out}"
        );
        assert!(out.contains(": Node_Data"), "{out}");
        // Unknown fallback + dispatch parse.
        assert!(out.contains("Node_Data_Unknown("), "{out}");
        assert!(
            out.contains("public fun Node_Data_parse(raw: Map<String, Any?>): Node_Data = when {"),
            "{out}"
        );
        assert!(
            out.contains("else -> Node_Data_Unknown_parse(raw)"),
            "{out}"
        );
    }

    #[test]
    fn fragment_spreads_become_key_impl_and_ref_props() {
        let ast = AST::ExactObject(ExactObject::new(vec![
            prop("id", AST::String),
            prop(
                "$fragmentSpreads",
                AST::FragmentReference(SortedStringKeyList::new(vec![
                    "UserFrag".intern(),
                    "NodeFrag".intern(),
                ])),
            ),
        ]));
        let out = print_export("FooQuery$data", &ast);
        assert!(!out.contains("__fragmentSpreads:"), "{out}");
        assert!(out.contains("public override val __id: DataID,"), "{out}");
        assert!(
            out.contains("public override val __fragments: Map<String, Map<String, Any?>>,"),
            "{out}"
        );
        // First spread (sorted) implemented directly, second is a ref prop.
        assert!(out.contains(") : NodeFrag_Key"), "{out}");
        assert!(
            out.contains("public val UserFrag_ref: UserFrag_Key,"),
            "{out}"
        );
        assert!(out.contains("pass a reader snapshot"), "{out}");
    }

    #[test]
    fn variables_implement_relay_variables() {
        let mut context = KotlinContext::default();
        context.enum_names.insert("Role".to_string());
        context.input_names.insert("FilterInput".to_string());
        let ast = AST::ExactObject(ExactObject::new(vec![
            prop(
                "role",
                AST::Nullable(Box::new(AST::Identifier("Role".intern()))),
            ),
            prop(
                "filter",
                AST::Nullable(Box::new(AST::Identifier("FilterInput".intern()))),
            ),
            prop("count", AST::RawType("Int".intern())),
        ]));
        let out = print_export_with("FooQuery$variables", &ast, context);
        assert!(out.contains(") : RelayVariables<FooQuery> {"), "{out}");
        assert!(
            out.contains("public override fun toVariablesMap()"),
            "{out}"
        );
        assert!(out.contains("Role.wireNameOf(it)"), "{out}");
        assert!(out.contains("takeUnless { it == Role.UNKNOWN__ }"), "{out}");
        assert!(out.contains("filter?.toVariablesMap()"), "{out}");
        assert!(out.contains("put(\"count\", count)"), "{out}");
        // Empty variables still implement the contract.
        let empty = print_export(
            "BarQuery$variables",
            &AST::ExactObject(ExactObject::new(vec![])),
        );
        assert!(
            empty.contains("public class BarQuery_Variables : RelayVariables<BarQuery> {"),
            "{empty}"
        );
        assert!(empty.contains("= emptyMap()"), "{empty}");
    }

    #[test]
    fn input_object_gets_to_variables_map() {
        let mut context = KotlinContext::default();
        context.input_names.insert("FilterInput".to_string());
        let ast = AST::ExactObject(ExactObject::new(vec![prop(
            "term",
            AST::Nullable(Box::new(AST::String)),
        )]));
        let out = print_export_with("FilterInput", &ast, context);
        assert!(out.contains("public fun toVariablesMap()"), "{out}");
        assert!(!out.contains("RelayVariables"), "{out}");
    }

    #[test]
    fn catch_result_parse_wrapping() {
        let ast = AST::ExactObject(ExactObject::new(vec![prop(
            "lastName",
            AST::GenericType {
                outer: "Result".intern(),
                inner: vec![AST::Nullable(Box::new(AST::String)), AST::Any],
            },
        )]));
        let out = print_export("FooQuery$data", &ast);
        assert!(
            out.contains("public val lastName: RelayResult<String?>,"),
            "{out}"
        );
        assert!(out.contains("as? RelayResult<*>"), "{out}");
        assert!(out.contains("RelayResult.Err(listOf(it))"), "{out}");
    }

    #[test]
    fn compose_immutable_annotation() {
        let context = KotlinContext {
            compose_immutable: true,
            ..Default::default()
        };
        let ast = AST::ExactObject(ExactObject::new(vec![prop("id", AST::String)]));
        let out = print_export_with("FooQuery$data", &ast, context);
        assert!(
            out.contains("@androidx.compose.runtime.Immutable\npublic data class FooQuery_Data("),
            "{out}"
        );
    }

    #[test]
    fn fragment_key_and_wrapper() {
        let mut printer = Box::new(KotlinPrinter::new());
        printer
            .write_export_type(
                "Foo_user$key",
                &AST::InexactObject(crate::writer::InexactObject::new(vec![])),
            )
            .unwrap();
        let out = printer.into_string();
        assert!(
            out.contains("public interface Foo_user_Key : FragmentRef<Foo_user_Data>"),
            "{out}"
        );

        let wrapper = AST::ExactObject(ExactObject::new(vec![
            prop("variables", AST::Identifier("FooQuery$variables".intern())),
            prop("response", AST::Identifier("FooQuery$data".intern())),
        ]));
        assert_eq!(print_export("FooQuery", &wrapper), "");
    }

    #[test]
    fn sanitize_names() {
        assert_eq!(sanitize_kotlin_name("Foo$data"), "Foo_Data");
        assert_eq!(sanitize_kotlin_name("Foo$variables"), "Foo_Variables");
        assert_eq!(
            sanitize_kotlin_name("$fragmentSpreads"),
            "__fragmentSpreads"
        );
    }
}
