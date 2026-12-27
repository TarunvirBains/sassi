//! Which serde attributes keep a derived type off the wire.

use quote::quote;
use sassi_codegen::{
    generate_json_schema_impl, generate_wire_form_impl, generate_wire_portable_impl,
    generate_wire_schema_impl, parse_cacheable_derive_options, token_text,
};
use syn::{DeriveInput, parse_quote};

fn expand(input: &DeriveInput) -> String {
    generate_wire_form_impl(input, &quote!(::sassi)).to_string()
}

fn refused(input: &DeriveInput) -> bool {
    expand(input).contains("ReadableFromTheWire")
}

#[test]
fn field_attributes() {
    let cases = [
        ("", false),
        ("#[serde(default)]", false),
        ("#[serde(rename = \"v\", alias = \"w\")]", false),
        ("#[serde(with = \"codec\")]", true),
        (
            "#[serde(with = \"codec\")] #[wire_schema(version = \"1\")]",
            false,
        ),
        ("#[serde(deserialize_with = \"lenient\")]", true),
        (
            "#[serde(serialize_with = \"a\", deserialize_with = \"b\")]",
            true,
        ),
        (
            "#[serde(serialize_with = \"a\", deserialize_with = \"b\")] #[wire_schema(version = \"1\")]",
            false,
        ),
        ("#[serde(serialize_with = \"mask\")]", true),
        ("#[serde(skip)]", true),
        ("#[serde(skip_serializing)]", true),
        ("#[serde(skip_deserializing)]", true),
        ("#[serde(rename = \"v\")] #[serde(skip)]", true),
        ("#[cfg_attr(feature = \"api\", serde(skip))]", true),
        ("#[cfg_attr(true, serde(skip))]", true),
        ("#[cfg_attr(a, cfg_attr(b, serde(skip)))]", true),
        ("#[cfg_attr(a, doc = \"text\", allow(unused))]", false),
        // Not attributes `syn` can read, so nobody knows what they do.
        ("#[serde(skip = = 1)]", true),
        ("#[cfg_attr(a, serde(skip = = 1))]", true),
        ("#[serde(flatten)]", true),
        ("#[serde(skip_serializing_if = \"Option::is_none\")]", true),
    ];
    for (attr, expected) in cases {
        let input: DeriveInput = syn::parse_str(&format!(
            "struct Row {{ id: u64, {attr} value: Option<i32> }}"
        ))
        .unwrap();
        assert_eq!(refused(&input), expected, "{attr}");
    }
}

#[test]
fn container_attributes() {
    let cases = [
        ("#[serde(rename_all = \"camelCase\", default)]", false),
        ("#[serde(tag = \"kind\")]", true),
        ("#[serde(into = \"Dto\")]", true),
        ("#[serde(from = \"Dto\")]", true),
        ("#[serde(into = \"Dto\", try_from = \"Dto\")]", false),
    ];
    for (attr, expected) in cases {
        let input: DeriveInput =
            syn::parse_str(&format!("{attr} struct Row {{ id: u64 }}")).unwrap();
        assert_eq!(refused(&input), expected, "{attr}");
    }
}

/// The type of a tuple field and of an enum variant is looked into as well.
#[test]
fn nested_types() {
    let cases = [
        ("struct Pair(u8, #[serde(default)] u8);", false),
        ("struct Unit;", false),
        (
            "enum Kind { A, B(u8), #[serde(rename = \"d\")] C { d: u8 } }",
            false,
        ),
        ("#[serde(transparent)] struct Id(u64);", false),
        (
            "struct Pair(#[serde(skip_serializing_if = \"Option::is_none\")] Option<u8>, u8);",
            true,
        ),
        (
            "enum Kind { A(#[serde(skip_serializing_if = \"Option::is_none\")] Option<u8>, u8) }",
            true,
        ),
        ("enum Kind { A { #[serde(skip_serializing)] a: u8 } }", true),
        ("enum Kind { #[serde(skip)] A, B }", true),
        ("enum Kind { A, #[serde(other)] B }", true),
        ("enum Kind { #[serde(with = \"codec\")] A(u8) }", true),
        ("#[serde(untagged)] enum Kind { A(u8) }", true),
        ("#[serde(tag = \"kind\")] enum Kind { A { a: u8 } }", true),
        ("#[serde(into = \"Dto\")] enum Kind { A }", true),
        (
            "#[serde(into = \"Dto\", from = \"Dto\")] enum Kind { #[serde(skip)] A }",
            false,
        ),
    ];
    for (source, expected) in cases {
        let out = generate_wire_schema_impl(&syn::parse_str(source).unwrap(), &quote!(::sassi));
        assert_eq!(
            out.to_string().contains("ReadableFromTheWire"),
            expected,
            "{source}"
        );
    }
}

/// What the expansion says about conversions, which no type shows.
#[test]
fn a_conversion_is_part_of_the_schema() {
    let base = "struct Size { id: u64, #[wire_schema(version = \"1\")] width: i32 }";
    let same = "struct Size { id: u64, #[serde(default, rename = \"w\")] #[wire_schema(version = \"1\")] width: i32 }";
    assert_eq!(
        expand(&syn::parse_str(base).unwrap()),
        expand(&syn::parse_str(same).unwrap())
    );
    let mut seen = vec![expand(&syn::parse_str(base).unwrap())];
    for other in [
        "struct Size { id: u64, #[serde(with = \"feet\")] #[wire_schema(version = \"1\")] width: i32 }",
        "struct Size { id: u64, #[serde(with = \"metres\")] #[wire_schema(version = \"1\")] width: i32 }",
        "struct Size { id: u64, #[serde(with = \"feet\")] #[wire_schema(version = \"2\")] width: i32 }",
        "#[serde(into = \"A\", from = \"A\")] struct Size { id: u64, width: i32 }",
        "#[serde(into = \"B\", from = \"B\")] struct Size { id: u64, width: i32 }",
        "#[serde(into = \"B\", try_from = \"B\")] struct Size { id: u64, width: i32 }",
    ] {
        let out = expand(&syn::parse_str(other).unwrap());
        assert!(!seen.contains(&out), "{other}");
        seen.push(out);
    }
}

#[test]
fn a_misused_version_is_an_error() {
    for (attr, message) in [
        ("#[wire_schema]", "expected attribute arguments"),
        ("#[wire_schema()]", "expected `version"),
        ("#[wire_schema(version)]", "expected `=`"),
        ("#[wire_schema(version = 1)]", "expected string literal"),
        ("#[wire_schema(version = \"\")]", "`version` is empty"),
        ("#[wire_schema(name = \"a\")]", "expected `version"),
        (
            "#[wire_schema(version = \"1\", version = \"2\")]",
            "given twice",
        ),
    ] {
        let source = format!("struct Row {{ id: u64, {attr} a: u8 }}");
        let out = expand(&syn::parse_str(&source).unwrap());
        assert!(
            out.contains("compile_error") && out.contains(message),
            "{attr}: {out}"
        );
    }
}

/// A version that would be ignored is an error at the place where it stands, in
/// both forms and also for a type that is never stored.
#[test]
fn a_version_without_effect_is_an_error() {
    let on_the_type = "put the version on a field";
    let converted = "put the version on a field of the converted type";
    let not_stored = "the field is not stored";
    for (source, message) in [
        ("#[VERSION] struct Row { id: u64 }", on_the_type),
        ("#[VERSION] enum Kind { A }", on_the_type),
        ("enum Kind { #[VERSION] A(u8) }", on_the_type),
        (
            "#[serde(into = \"Dto\", from = \"Dto\")] struct Row { id: u64, #[VERSION] a: u8 }",
            converted,
        ),
        (
            "#[serde(into = \"Dto\", try_from = \"Dto\")] struct Row(#[VERSION] u8);",
            converted,
        ),
        (
            "#[serde(into = \"Dto\", from = \"Dto\")] enum Kind { A(#[VERSION] u8) }",
            converted,
        ),
        (
            "struct Row { id: u64, #[serde(skip)] #[VERSION] a: u8 }",
            not_stored,
        ),
        (
            "struct Row { id: u64, #[serde(skip_serializing, skip_deserializing)] #[VERSION] a: u8 }",
            not_stored,
        ),
        (
            "enum Kind { #[serde(skip)] A(#[VERSION] u8), B }",
            not_stored,
        ),
    ] {
        let input = syn::parse_str(&source.replace("VERSION", "schema(version = \"1\")")).unwrap();
        let json = generate_json_schema_impl(&input, quote!(S), quote!(s), "schema");
        let wire = source.replace("VERSION", "wire_schema(version = \"1\")");
        let input = syn::parse_str(&wire).unwrap();
        let wire = generate_wire_schema_impl(&input, &quote!(::sassi));
        for out in [json.to_string(), wire.to_string()] {
            assert!(
                out.contains("compile_error") && out.contains(message),
                "{source}: {out}"
            );
        }
    }
    let row = "struct Row { id: u64, #[serde(skip)] #[wire_schema(version = \"1\")] a: u8 }";
    assert!(expand(&syn::parse_str(row).unwrap()).contains("compile_error"));
}

/// Inside itself a type stands for "the type being described" only with its own
/// arguments. With others it is another type.
#[test]
fn a_type_with_other_arguments_inside_itself_needs_a_version() {
    for (source, refused) in [
        ("struct T0 { a: Vec<T0>, b: Box<Self> }", false),
        ("struct T1<A> { a: A, b: Box<T1<A>>, c: Box<Self> }", false),
        (
            "struct T2<'a, A, const N: u8> { a: Vec<T2<'a, A, N>>, b: Cow<'a, A> }",
            false,
        ),
        (
            "struct T3<'a, A, const N: u8> { a: Vec<T3<'static, A, { N }>>, b: Cow<'a, A> }",
            false,
        ),
        ("enum T4<A> { Leaf(A), Node(Box<T4<u8>>) }", true),
        ("enum T5<A> { Leaf(A), Node(Vec<T5<Vec<A>>>) }", true),
        ("struct T6<A, B> { a: A, b: B, c: Box<T6<B, A>> }", true),
        ("struct T7<A = u8> { a: A, b: Box<T7> }", true),
        ("struct T8<A, B = u8> { a: A, b: B, c: Box<T8<A>> }", true),
        ("struct T9<const N: u8> { a: Vec<T9<3>> }", true),
        (
            "struct TA<A> { a: A, #[wire_schema(version = \"1\")] b: Box<TA<u8>> }",
            false,
        ),
    ] {
        let input = syn::parse_str(source).unwrap();
        let out = generate_wire_schema_impl(&input, &quote!(::sassi)).to_string();
        assert_eq!(out.contains("other type arguments"), refused, "{source}");
        assert_eq!(out.contains("ReadableFromTheWire"), refused, "{source}");
    }
}

/// JSON carries names, so nothing is refused and every attribute counts.
#[test]
fn the_json_form_counts_every_serde_attribute() {
    let expand = |source: &str| {
        let input = syn::parse_str(source).unwrap();
        let (path, support) = (quote!(::app::Schema), quote!(::app::support));
        generate_json_schema_impl(&input, path, support, "app_schema").to_string()
    };
    let mut seen = Vec::new();
    for source in [
        "struct Doc { a: Option<u8> }",
        "struct Doc { #[serde(skip_serializing_if = \"Option::is_none\")] a: Option<u8> }",
        "struct Doc { #[serde(rename = \"b\")] a: Option<u8> }",
        "struct Doc { #[serde(flatten)] a: Option<u8> }",
        "#[serde(rename_all = \"camelCase\")] struct Doc { a: Option<u8> }",
        "#[serde(tag = \"kind\")] enum Doc { A { a: Option<u8> } }",
        "#[serde(untagged)] enum Doc { A { a: Option<u8> } }",
        "struct Doc { #[serde(with = \"codec\")] #[app_schema(version = \"1\")] a: u8 }",
    ] {
        let out = expand(source);
        assert!(!out.contains("ReadableFromTheWire"), "{source}");
        assert!(out.contains("impl :: app :: Schema for Doc"), "{out}");
        assert!(!seen.contains(&out), "{source}");
        seen.push(out);
    }
    assert!(expand("struct Doc { #[serde(with = \"codec\")] a: u8 }").contains("app_schema"));
    // Not stored, so its type needs no schema.
    let skipped = expand("struct Doc { #[serde(skip)] a: Handle }");
    assert!(!skipped.contains("< Handle as"), "{skipped}");
}

#[test]
fn token_text_does_not_depend_on_spaces_or_invisible_groups() {
    let ty: proc_macro2::TokenStream = "Vec < u8 >".parse().unwrap();
    let group = proc_macro2::Group::new(proc_macro2::Delimiter::None, ty);
    let text = token_text(quote!(Map<(A, #group), [ u8; 4 ]>));
    assert_eq!(text, "Map<(A,Vec<u8>),[u8;4]>");
}

/// `cargo fmt` adds a comma after the last item of a list it breaks over lines.
#[test]
fn token_text_ignores_a_trailing_comma_that_formatting_adds() {
    let text = |source: &str| token_text(source.parse().unwrap());
    for (broken, joined) in [
        ("HashMap<String, Vec<u8,>,>", "HashMap<String, Vec<u8>>"),
        ("Cow<'a, str,>", "Cow<'a, str>"),
        ("(u8, u16,)", "(u8, u16)"),
        ("((u8,), u16,)", "((u8,), u16)"),
        ("(Map<A, B>, u16,)", "(Map<A, B>, u16)"),
        ("PhantomData<fn(u8,) -> u16>", "PhantomData<fn(u8) -> u16>"),
        ("Box<dyn FnMut(u8,) + Send>", "Box<dyn FnMut(u8) + Send>"),
        ("[(u8, u16,); 4]", "[(u8, u16); 4]"),
    ] {
        assert_eq!(text(broken), text(joined), "{broken}");
    }
}

/// The comma that makes a tuple of one element is part of the type.
#[test]
fn token_text_keeps_the_comma_of_a_tuple_of_one_element() {
    let text = |source: &str| token_text(source.parse().unwrap());
    for kept in [
        "(u8,)",
        "Vec<(u8,)>",
        "(Map<A, B>,)",
        "(fn(u8) -> Map<A, B>,)",
        "&'a (u8,)",
        "&mut (u8,)",
        "*const (u8,)",
        "fn() -> (u8,)",
    ] {
        assert!(text(kept).contains(",)"), "{kept}: {}", text(kept));
    }
}

#[test]
fn the_message_names_the_type_and_every_field() {
    let input: DeriveInput = parse_quote! {
        struct User {
            id: u64,
            #[serde(skip)]
            secret: String,
            #[serde(flatten)]
            rest: Extra,
        }
    };
    let out = expand(&input);
    for part in ["`User`", "field `secret`", "`serde(skip)`", "field `rest`"] {
        assert!(out.contains(part), "missing {part}: {out}");
    }
}

#[test]
fn a_portable_type_is_rejected_at_the_attribute() {
    let input: DeriveInput = parse_quote! {
        #[cacheable(wire_portable)]
        struct Row {
            id: u64,
            #[serde(skip_serializing_if = "Option::is_none")]
            label: Option<String>,
        }
    };
    let options = parse_cacheable_derive_options(&input).unwrap();
    let err = generate_wire_portable_impl(&input, &options, &quote!(::sassi)).unwrap_err();
    assert!(err.to_string().contains("field `label`"), "{err}");
}
