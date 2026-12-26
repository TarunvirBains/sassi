//! The `WireForm` impl of a derived type, and the serde attributes that rule
//! it out.

use proc_macro2::{Delimiter, Span, TokenStream, TokenTree};
use quote::quote;
use syn::{
    Attribute, Data, DeriveInput, Fields, Meta, Token, parse::ParseStream, punctuated::Punctuated,
    spanned::Spanned,
};

/// Emit `impl WireForm for T` for a type that also implements serde's
/// `Serialize` and `Deserialize`.
///
/// `SCHEMA` is a fingerprint of the field names, the field types as written and
/// the conversions named in serde attributes, all in order, read through
/// [`token_text`]. It sees the text of a type and nothing behind it.
///
/// When a serde attribute would make the postcard body unreadable or lose a
/// value, the impl instead carries a bound that never holds: the type stays
/// usable in L1, and giving it to a backend or snapshot is a compile error that
/// names the field.
pub fn generate_wire_form_impl(input: &DeriveInput, sassi_path: &TokenStream) -> TokenStream {
    let name = &input.ident;
    let refusals = wire_refusals(input);
    if refusals.is_empty() {
        let schema = schema(input);
        // The `for<'a>` defers each bound to the use of the impl; without it a
        // type that never derives serde would fail here.
        return quote! {
            #sassi_path::__wire_form! {
                impl #sassi_path::wire::WireForm for #name
                where
                    for<'a> #name: #sassi_path::__private::serde::Serialize
                        + #sassi_path::__private::serde::de::DeserializeOwned,
                {
                    const SCHEMA: ::core::option::Option<u64> =
                        ::core::option::Option::Some(#schema);
                }
            }
        };
    }
    let reasons: Vec<String> = refusals.iter().map(ToString::to_string).collect();
    let message = format!(
        "`{name}` cannot be written to a cache backend or snapshot: {}",
        reasons.join("; ")
    );
    // The bound is on `()`: rustc shows a message only for a bound on another
    // type than the one being asked about.
    quote! {
        #sassi_path::__wire_form! {
            const _: () = {
                #[diagnostic::on_unimplemented(
                    message = #message,
                    label = "refused because of a serde attribute"
                )]
                pub trait __ReadableFromTheWire {}

                impl #sassi_path::wire::WireForm for #name
                where
                    for<'a> (): __ReadableFromTheWire,
                    for<'a> #name: #sassi_path::__private::serde::Serialize
                        + #sassi_path::__private::serde::de::DeserializeOwned,
                {}
            };
        }
    }
}

/// Serde attributes under which another type or function decides the bytes.
const CONVERSIONS: [&str; 6] = [
    "into",
    "from",
    "try_from",
    "with",
    "serialize_with",
    "deserialize_with",
];

/// The 64-bit FNV-1a hash of what [`generate_wire_form_impl`] lists. Stored
/// entries carry it: computing it differently rejects all of them.
fn schema(input: &DeriveInput) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut add = |tokens: TokenStream| {
        let text = token_text(tokens);
        // 0xff occurs in no UTF-8 text and ends each part.
        for byte in text.bytes().chain([0xff]) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    };
    let add_conversions = |attrs: &[Attribute], add: &mut dyn FnMut(TokenStream)| {
        let metas = serde_metas(attrs, &mut Vec::new());
        for name in CONVERSIONS {
            for meta in metas.iter().filter(|meta| meta.path().is_ident(name)) {
                add(quote!(#meta));
            }
        }
    };
    add_conversions(&input.attrs, &mut add);
    if let Data::Struct(data) = &input.data {
        for field in &data.fields {
            let (name, ty) = (&field.ident, &field.ty);
            add(quote!(#name));
            add(quote!(#ty));
            add_conversions(&field.attrs, &mut add);
        }
    }
    hash
}

/// `tokens` as text without spaces, for a schema fingerprint.
///
/// The spaces and invisible groups in `TokenStream::to_string` are up to the
/// compiler, and builds by two compilers must agree. A trailing comma that
/// `cargo fmt` adds to a list it breaks over lines is left out too: before a
/// closing angle bracket, and before the closing parenthesis of an argument
/// list or of a tuple of two or more. The comma of `(T,)` stays.
pub fn token_text(tokens: TokenStream) -> String {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    let mut text = String::new();
    for (at, token) in tokens.iter().enumerate() {
        match token {
            TokenTree::Group(group) => {
                let (open, close) = match group.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::Brace => ("{", "}"),
                    Delimiter::None => ("", ""),
                };
                let mut inner: Vec<TokenTree> = group.stream().into_iter().collect();
                if group.delimiter() == Delimiter::Parenthesis
                    && inner.last().is_some_and(|last| is_punct(last, ','))
                {
                    let arguments = at > 0 && takes_arguments(&tokens[at - 1]);
                    if arguments || top_level_commas(&inner) > 1 {
                        inner.pop();
                    }
                }
                text.push_str(open);
                text.push_str(&token_text(inner.into_iter().collect()));
                text.push_str(close);
            }
            _ if is_punct(token, ',')
                && tokens.get(at + 1).is_some_and(|next| is_punct(next, '>')) => {}
            _ => text.push_str(&token.to_string()),
        }
    }
    text
}

fn is_punct(token: &TokenTree, character: char) -> bool {
    matches!(token, TokenTree::Punct(punct) if punct.as_char() == character)
}

/// Whether parentheses after `token` hold the arguments of a function type, not
/// a tuple.
fn takes_arguments(token: &TokenTree) -> bool {
    const BEFORE_ARGUMENTS: [&str; 7] = [
        "fn",
        "Fn",
        "FnMut",
        "FnOnce",
        "AsyncFn",
        "AsyncFnMut",
        "AsyncFnOnce",
    ];
    matches!(token, TokenTree::Ident(ident) if BEFORE_ARGUMENTS.iter().any(|name| ident == name))
}

/// The commas of a list that separate its items, not the parameters of one.
fn top_level_commas(tokens: &[TokenTree]) -> usize {
    let mut depth = 0_usize;
    let mut commas = 0;
    for (at, token) in tokens.iter().enumerate() {
        // The `>` of `->` closes nothing.
        let arrow = at > 0 && is_punct(&tokens[at - 1], '-');
        if is_punct(token, '<') {
            depth += 1;
        } else if is_punct(token, '>') && !arrow {
            depth = depth.saturating_sub(1);
        } else if is_punct(token, ',') && depth == 0 {
            commas += 1;
        }
    }
    commas
}

/// Every serde attribute on `input` under which postcard, which writes values
/// by position and without names, could not give the value back.
///
/// This reads attributes. It cannot judge a hand-written serde impl, or a pair
/// of conversions the author declares as inverses (`with`, or `into` together
/// with `from`).
pub(crate) fn wire_refusals(input: &DeriveInput) -> Vec<syn::Error> {
    let mut found = Vec::new();
    let container = serde_metas(&input.attrs, &mut found);
    let has = |name: &str| container.iter().find(|meta| meta.path().is_ident(name));

    match (has("into"), has("from").or_else(|| has("try_from"))) {
        // The fields' own attributes do not shape the converted value.
        (Some(_), Some(_)) => return found,
        (Some(one), None) | (None, Some(one)) => found.push(syn::Error::new(
            one.span(),
            "the type is converted on only one side; declare `into` together with `from` or \
             `try_from`",
        )),
        (None, None) => {}
    }
    if let Some(meta) = has("tag") {
        found.push(syn::Error::new(
            meta.span(),
            "the type has `serde(tag)`, and the wire has no field names",
        ));
    }

    let Data::Struct(data) = &input.data else {
        return found;
    };
    let Fields::Named(fields) = &data.fields else {
        return found;
    };
    for field in &fields.named {
        let name = field.ident.as_ref().expect("named field");
        let metas = serde_metas(&field.attrs, &mut found);
        let has = |name: &str| metas.iter().find(|meta| meta.path().is_ident(name));
        let mut refuse = |span: Span, why: &str| {
            found.push(syn::Error::new(span, format!("field `{name}` {why}")));
        };

        for omit in ["skip", "skip_serializing", "skip_deserializing"] {
            if let Some(meta) = has(omit) {
                refuse(
                    meta.span(),
                    &format!("has `serde({omit})`, so its value would be lost"),
                );
            }
        }
        if let Some(meta) = has("skip_serializing_if") {
            refuse(
                meta.span(),
                "has `serde(skip_serializing_if)`, and the wire has no place for a missing \
                 field; remove the attribute, or cache a separate type",
            );
        }
        if let Some(meta) = has("flatten") {
            refuse(
                meta.span(),
                "has `serde(flatten)`, and the wire has no field names",
            );
        }
        match (has("serialize_with"), has("deserialize_with")) {
            (Some(meta), None) => refuse(
                meta.span(),
                "has `serde(serialize_with)` without a matching `deserialize_with`",
            ),
            (None, Some(meta)) => refuse(
                meta.span(),
                "has `serde(deserialize_with)` without a matching `serialize_with`",
            ),
            _ => {}
        }
    }
    found
}

/// Serde metas on `attrs`, including those inside `cfg_attr`, whatever its
/// condition. An attribute that cannot be read is added to `errors`.
fn serde_metas(attrs: &[Attribute], errors: &mut Vec<syn::Error>) -> Vec<Meta> {
    let mut found = Vec::new();
    for attr in attrs {
        if let Err(err) = collect_serde(&attr.meta, &mut found) {
            errors.push(syn::Error::new(
                attr.span(),
                format!("a serde attribute cannot be read: {err}"),
            ));
        }
    }
    found
}

fn collect_serde(meta: &Meta, found: &mut Vec<Meta>) -> syn::Result<()> {
    let Meta::List(list) = meta else {
        return Ok(());
    };
    if list.path.is_ident("serde") {
        found.extend(list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?);
    } else if list.path.is_ident("cfg_attr") {
        for meta in list.parse_args_with(conditional_attributes)? {
            collect_serde(&meta, found)?;
        }
    }
    Ok(())
}

/// The attributes of `cfg_attr(condition, attribute, ...)`. The condition is
/// not an attribute (`true` is one), so it is skipped unread.
fn conditional_attributes(input: ParseStream<'_>) -> syn::Result<Punctuated<Meta, Token![,]>> {
    while !input.is_empty() && !input.peek(Token![,]) {
        input.parse::<TokenTree>()?;
    }
    input.parse::<Option<Token![,]>>()?;
    Punctuated::parse_terminated(input)
}
