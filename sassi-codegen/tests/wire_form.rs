//! Which serde attributes keep a derived type off the wire.

use quote::quote;
use sassi_codegen::{
    generate_wire_form_impl, generate_wire_portable_impl, parse_cacheable_derive_options,
    token_text,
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
        ("#[serde(with = \"codec\")]", false),
        ("#[serde(deserialize_with = \"lenient\")]", true),
        (
            "#[serde(serialize_with = \"a\", deserialize_with = \"b\")]",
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

#[test]
fn the_fingerprint_follows_what_is_stored() {
    let schema = |source: &str| {
        let out = expand(&syn::parse_str(source).unwrap());
        let (_, rest) = out.split_once("Some (").expect("a fingerprint");
        rest.split_once(')').unwrap().0.to_owned()
    };
    let base = schema("struct Size { id: u64, width: i32, height: i32 }");
    for same in [
        "pub struct Size { pub id: u64, #[serde(default, rename = \"w\")] width: i32, height: i32 }",
        "#[serde(rename_all = \"camelCase\")] struct Size { /** Text. */ id: u64, width: i32, height: i32, }",
    ] {
        assert_eq!(schema(same), base, "{same}");
    }
    let mut seen = vec![base];
    for other in [
        "struct Size { id: u64, height: i32, width: i32 }",
        "struct Size { id: u64, width: i32 }",
        "struct Size { id: u64, width: i32, high: i32 }",
        "struct Size { id: u64, width: i32, height: i64 }",
        "struct Size { id: u64, width: i32, height: Option<i32> }",
        "struct Size { id: u64, width: i32, #[serde(with = \"feet\")] height: i32 }",
        "struct Size { id: u64, width: i32, #[serde(with = \"metres\")] height: i32 }",
        "struct Size { id: u64, #[serde(with = \"feet\")] width: i32, height: i32 }",
        "#[serde(into = \"A\", from = \"A\")] struct Size { id: u64, width: i32, height: i32 }",
        "#[serde(into = \"B\", from = \"B\")] struct Size { id: u64, width: i32, height: i32 }",
    ] {
        let schema = schema(other);
        assert!(!seen.contains(&schema), "{other}");
        seen.push(schema);
    }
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
