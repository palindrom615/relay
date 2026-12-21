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
//! This printer maps that onto idiomatic Kotlin declarations:
//!
//! - exact/inexact objects become `data class`es; nested anonymous objects
//!   are hoisted into named declarations (`Parent_Prop`)
//! - unions of objects become a `sealed interface` with one `data class`
//!   variant per branch (`As<Typename>`, plus `Unknown` for `%other`)
//! - unions of string literals become `enum class`es with an `UNKNOWN__`
//!   entry for `%future added value` and a `safeValueOf` helper
//! - `Nullable` becomes `T?`, `ReadOnlyArray` becomes `List<T>`
//! - export names are sanitized: `Foo$data` -> `Foo_Data`,
//!   `Foo$variables` -> `Foo_Variables`, `Foo$key` -> `Foo_Key`
//! - the operation wrapper type (`{variables, response}`) is not emitted;
//!   the artifact object carries the request node instead
//! - fragment spreads surface as a `__fragmentSpreads: Set<String>`
//!   property (the JS `$fragmentSpreads` marker); per-fragment key
//!   properties are an integration-layer concern
//!
//! Known lossy mappings (documented, not silent): mixed scalar unions and
//! JS-only AST nodes (`PropertyType`, `ReturnTypeOf*`, `Local3DPayload`)
//! degrade to `Any?`.

use std::collections::HashMap;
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

pub struct KotlinPrinter {
    result: String,
    /// Hoisted nested declarations waiting to be emitted, in order.
    pending: Vec<(String, AST)>,
    /// Declaration name -> rendered AST fingerprint, for dedupe/collisions.
    declared: HashMap<String, String>,
    anonymous_counter: usize,
}

impl Default for KotlinPrinter {
    fn default() -> Self {
        Self::new()
    }
}

impl KotlinPrinter {
    pub fn new() -> Self {
        Self {
            result: String::new(),
            pending: Vec::new(),
            declared: HashMap::new(),
            anonymous_counter: 0,
        }
    }

    /// Register a hoisted declaration; returns the (possibly suffixed) name
    /// to reference it by. Identical re-registrations dedupe.
    fn declare(&mut self, suggested: &str, ast: &AST) -> String {
        let fingerprint = format!("{ast:?}");
        let mut name = sanitize_kotlin_name(suggested);
        let mut suffix = 2;
        loop {
            match self.declared.get(&name) {
                None => {
                    self.declared.insert(name.clone(), fingerprint);
                    self.pending.push((name.clone(), ast.clone()));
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
            for (name, ast) in pending {
                self.write_declaration(&name, &ast)?;
            }
        }
        Ok(())
    }

    /// Render an AST as a Kotlin type reference. `suggested_name` names
    /// hoisted declarations for anonymous objects/unions.
    fn render_type(&mut self, ast: &AST, suggested_name: &str) -> String {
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
                let inner = self.render_type(of_type, &format!("{suggested_name}Item"));
                format!("List<{inner}>")
            }
            AST::Nullable(of_type) => {
                let inner = self.render_type(of_type, suggested_name);
                if inner.ends_with('?') {
                    inner
                } else {
                    format!("{inner}?")
                }
            }
            AST::NonNullable(of_type) => {
                let inner = self.render_type(of_type, suggested_name);
                inner.trim_end_matches('?').to_string()
            }
            AST::ExactObject(_) | AST::InexactObject(_) => self.declare(suggested_name, ast),
            AST::Union(members) => self.render_union(members, suggested_name),
            AST::Callable(return_type) => {
                let inner = self.render_type(return_type, suggested_name);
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
                    .map(|t| self.render_type(t, suggested_name))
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

    fn render_union(&mut self, members: &[AST], suggested_name: &str) -> String {
        // `T | null | undefined` collapses to `T?`.
        let non_null: Vec<&AST> = members
            .iter()
            .filter(|m| !matches!(m, AST::RawType(raw) if matches!(raw.lookup(), "null" | "undefined" | "void")))
            .collect();
        if non_null.len() < members.len() {
            if non_null.len() == 1 {
                let inner = self.render_type(non_null[0], suggested_name);
                return if inner.ends_with('?') {
                    inner
                } else {
                    format!("{inner}?")
                };
            }
            let union = AST::Union(crate::writer::SortedASTList::new(
                non_null.into_iter().cloned().collect(),
            ));
            let inner = self.render_union_inner(&union, suggested_name);
            return if inner.ends_with('?') {
                inner
            } else {
                format!("{inner}?")
            };
        }
        self.render_union_inner(
            &AST::Union(crate::writer::SortedASTList::new(members.to_vec())),
            suggested_name,
        )
    }

    fn render_union_inner(&mut self, ast: &AST, suggested_name: &str) -> String {
        let AST::Union(members) = ast else {
            return self.render_type(ast, suggested_name);
        };
        let all_string_literals = members
            .iter()
            .all(|m| matches!(m, AST::StringLiteral(_) | AST::OtherTypename));
        let all_objects = members
            .iter()
            .all(|m| matches!(m, AST::ExactObject(_) | AST::InexactObject(_)));
        if all_string_literals || all_objects {
            self.declare(suggested_name, ast)
        } else if members.len() == 1 {
            self.render_type(&members[0], suggested_name)
        } else {
            // Mixed scalar union: no faithful Kotlin type; degrade loudly
            // in docs, silently here (Any? accepts every branch).
            "Any?".to_string()
        }
    }

    fn write_declaration(&mut self, name: &str, ast: &AST) -> FmtResult {
        match ast {
            AST::ExactObject(object) => self.write_data_class(name, object, None, &[]),
            AST::InexactObject(object) => self.write_data_class(name, object, None, &[]),
            AST::Union(members) => {
                let all_string_literals = members
                    .iter()
                    .all(|m| matches!(m, AST::StringLiteral(_) | AST::OtherTypename));
                if all_string_literals {
                    self.write_enum(name, members)
                } else {
                    self.write_sealed(name, members)
                }
            }
            other => {
                let rendered = self.render_type(other, &format!("{name}Value"));
                writeln!(self.result, "public typealias {name} = {rendered}")?;
                self.flush_pending()
            }
        }
    }

    fn write_enum(&mut self, name: &str, members: &[AST]) -> FmtResult {
        let mut entries: Vec<(String, String)> = Vec::new(); // (entry, wire)
        for member in members {
            let wire = match member {
                AST::StringLiteral(literal) => literal.lookup().to_string(),
                _ => "%other".to_string(),
            };
            let entry = if wire == "%future added value" || wire == "%other" {
                "UNKNOWN__".to_string()
            } else {
                let mut e = wire.clone();
                while matches!(e.as_str(), "name" | "ordinal" | "entries") {
                    e.push('_');
                }
                escape_keyword(&e)
            };
            if !entries.iter().any(|(existing, _)| *existing == entry) {
                entries.push((entry, wire));
            }
        }
        if !entries.iter().any(|(e, _)| e == "UNKNOWN__") {
            entries.push(("UNKNOWN__".to_string(), "%future added value".to_string()));
        }
        writeln!(self.result, "public enum class {name} {{")?;
        for (entry, _) in &entries {
            writeln!(self.result, "    {entry},")?;
        }
        writeln!(self.result, "    ;")?;
        writeln!(self.result, "    public companion object {{")?;
        writeln!(
            self.result,
            "        public fun safeValueOf(raw: String?): {name} = when (raw) {{"
        )?;
        for (entry, wire) in &entries {
            if entry != "UNKNOWN__" {
                writeln!(self.result, "            \"{wire}\" -> {entry}")?;
            }
        }
        writeln!(self.result, "            else -> UNKNOWN__")?;
        writeln!(self.result, "        }}")?;
        writeln!(self.result, "    }}")?;
        writeln!(self.result, "}}")?;
        writeln!(self.result)
    }

    /// Props of an object AST as (key, value, optional, is_getter_setter).
    fn object_props<'a>(props: &'a [Prop]) -> Vec<(StringKey, &'a AST, bool, bool)> {
        let mut out = Vec::new();
        for prop in props {
            match prop {
                Prop::KeyValuePair(kvp) => {
                    // `$fragmentType` is the JS masking marker; the
                    // `<Fragment>_Key` interface carries that role in Kotlin.
                    if kvp.key.lookup() == "$fragmentType" {
                        continue;
                    }
                    out.push((kvp.key, &kvp.value, kvp.optional, false));
                }
                Prop::GetterSetterPair(pair) => {
                    out.push((pair.key, &pair.getter_return_value, false, true));
                }
                Prop::Spread(_) => {}
            }
        }
        out
    }

    fn write_data_class(
        &mut self,
        name: &str,
        props: &[Prop],
        supertype: Option<&str>,
        common_keys: &[String],
    ) -> FmtResult {
        let props = Self::object_props(props);
        let supertype_suffix = match supertype {
            Some(parent) => format!(" : {parent}"),
            None => String::new(),
        };
        if props.is_empty() {
            writeln!(self.result, "public class {name}{supertype_suffix}")?;
            writeln!(self.result)?;
            return self.flush_pending();
        }
        writeln!(self.result, "public data class {name}(")?;
        for (key, value, optional, is_var) in &props {
            let prop_name = sanitize_kotlin_name(key.lookup());
            // Discriminated-union branch: literal __typename with default.
            if prop_name == "__typename"
                && let AST::StringLiteral(literal) = value
            {
                let override_kw = if common_keys.iter().any(|k| k == "__typename") {
                    "override "
                } else {
                    ""
                };
                writeln!(
                    self.result,
                    "    public {override_kw}val __typename: String = \"{}\",",
                    literal.lookup()
                )?;
                continue;
            }
            let suggested = format!("{name}_{}", capitalize(&prop_name));
            let mut rendered = self.render_type(value, &suggested);
            let mut default = "";
            if *optional {
                if !rendered.ends_with('?') {
                    rendered = format!("{rendered}?");
                }
                default = " = null";
            }
            let override_kw = if common_keys.contains(&prop_name) {
                "override "
            } else {
                ""
            };
            let val_var = if *is_var { "var" } else { "val" };
            writeln!(
                self.result,
                "    public {override_kw}{val_var} {}: {rendered}{default},",
                escape_keyword(&prop_name)
            )?;
        }
        writeln!(self.result, "){supertype_suffix}")?;
        writeln!(self.result)?;
        self.flush_pending()
    }

    fn write_sealed(&mut self, name: &str, members: &[AST]) -> FmtResult {
        // Collect branch prop sets to find common properties.
        let branches: Vec<Vec<(StringKey, &AST, bool, bool)>> = members
            .iter()
            .map(|m| match m {
                AST::ExactObject(object) => Self::object_props(object),
                AST::InexactObject(object) => Self::object_props(object),
                _ => Vec::new(),
            })
            .collect();
        let mut common: Vec<(String, String)> = Vec::new(); // (prop, rendered type)
        if let Some(first) = branches.first() {
            for (key, value, optional, _) in first {
                let prop_name = sanitize_kotlin_name(key.lookup());
                let in_all = branches.iter().all(|branch| {
                    branch
                        .iter()
                        .any(|(k, _, _, _)| sanitize_kotlin_name(k.lookup()) == prop_name)
                });
                if in_all {
                    let rendered = if prop_name == "__typename" {
                        "String".to_string()
                    } else {
                        let suggested = format!("{name}_{}", capitalize(&prop_name));
                        let mut r = self.render_type(value, &suggested);
                        if *optional && !r.ends_with('?') {
                            r = format!("{r}?");
                        }
                        r
                    };
                    common.push((prop_name, rendered));
                }
            }
        }
        let common_keys: Vec<String> = common.iter().map(|(k, _)| k.clone()).collect();
        writeln!(self.result, "public sealed interface {name} {{")?;
        for (prop_name, rendered) in &common {
            writeln!(
                self.result,
                "    public val {}: {rendered}",
                escape_keyword(prop_name)
            )?;
        }
        writeln!(self.result, "}}")?;
        writeln!(self.result)?;
        for (index, member) in members.iter().enumerate() {
            let props = match member {
                AST::ExactObject(object) => &object[..],
                AST::InexactObject(object) => &object[..],
                _ => continue,
            };
            let typename = Self::object_props(props)
                .into_iter()
                .find_map(|(key, value, _, _)| {
                    if key.lookup() == "__typename" {
                        match value {
                            AST::StringLiteral(literal) => Some(literal.lookup().to_string()),
                            AST::OtherTypename => Some("Unknown".to_string()),
                            _ => None,
                        }
                    } else {
                        None
                    }
                });
            let variant_name = match typename {
                Some(t) if t == "Unknown" => format!("{name}_Unknown"),
                Some(t) => format!("{name}_As{}", sanitize_kotlin_name(&t)),
                None => format!("{name}_Variant{}", index + 1),
            };
            // Register so nested references dedupe against this name.
            self.declared
                .insert(variant_name.clone(), format!("{member:?}"));
            self.write_data_class(&variant_name, props, Some(name), &common_keys)?;
        }
        self.flush_pending()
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
        let rendered = self.render_type(ast, &suggested);
        write!(self.result, "{rendered}")?;
        self.flush_pending()
    }

    fn write_type_assertion(&mut self, _name: &str, _ast: &AST) -> FmtResult {
        // Provided-variables / resolver assertions are JS type-level checks
        // with no Kotlin equivalent in v1.
        Ok(())
    }

    fn write_export_type(&mut self, name: &str, ast: &AST) -> FmtResult {
        // Operation wrapper `{variables, response, rawResponse?}`: not
        // emitted for Kotlin; the artifact object carries the node and
        // `Foo_Data` / `Foo_Variables` are the public types.
        if !name.contains('$')
            && let AST::ExactObject(object) = ast
        {
            let keys: Vec<&str> = Self::object_props(object)
                .iter()
                .map(|(k, _, _, _)| k.lookup())
                .collect();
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
        self.declared.insert(decl_name.clone(), format!("{ast:?}"));
        self.write_declaration(&decl_name, ast)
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
        let mut printer = Box::new(KotlinPrinter::new());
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
    }

    #[test]
    fn enum_union_becomes_enum_class() {
        let ast = AST::Union(SortedASTList::new(vec![
            AST::StringLiteral(StringLiteral("ADMIN".intern())),
            AST::StringLiteral(StringLiteral("USER".intern())),
            AST::StringLiteral(StringLiteral("%future added value".intern())),
        ]));
        let out = print_export("Role", &ast);
        assert!(out.contains("public enum class Role {"), "{out}");
        assert!(out.contains("UNKNOWN__,"), "{out}");
        assert!(out.contains("fun safeValueOf(raw: String?): Role"), "{out}");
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
