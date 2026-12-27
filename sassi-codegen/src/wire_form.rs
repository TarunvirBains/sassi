//! The `WireForm` impl of a derived type.

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::quote;
use syn::DeriveInput;

use crate::wire_schema::{SchemaTarget, compile_error, describe, refusal, schema_impl_for};

/// Emit `impl WireForm for T` and `impl WireSchema for T` for a type that also
/// implements serde's `Serialize` and `Deserialize`.
///
/// `WireForm::SCHEMA` covers the fields and leaves out the name of the type:
/// the header has the name from `cache_type_name`. `WireSchema` is for another
/// type that contains this one. See
/// [`generate_wire_schema_impl`](crate::generate_wire_schema_impl).
///
/// When a serde attribute would make the postcard body unreadable or lose a
/// value, both impls carry a bound that never holds: the type stays usable in
/// L1, and giving it to a backend or snapshot is a compile error that names the
/// field.
pub fn generate_wire_form_impl(input: &DeriveInput, sassi_path: &TokenStream) -> TokenStream {
    let name = &input.ident;
    let target = SchemaTarget::wire(sassi_path);
    let found = describe(input, &target);
    if let Some(error) = compile_error(&found.errors) {
        return error;
    }
    let schema_impl = schema_impl_for(input, &target, &found);
    let contents = &found.contents;
    let (refusal, bounds, schema) = match refusal(name, &found.refusals) {
        Some((declaration, bound)) => (declaration, vec![bound], quote!(None)),
        None => (TokenStream::new(), found.bounds, quote!(Some(#contents))),
    };
    // The `for<'a>` defers each bound to the use of the impl; without it a type
    // that never derives serde would fail here.
    quote! {
        #sassi_path::__wire_form! {
            #schema_impl
            const _: () = {
                #refusal
                impl #sassi_path::wire::WireForm for #name
                where
                    #(#bounds,)*
                    for<'a> #name: #sassi_path::__private::serde::Serialize
                        + #sassi_path::__private::serde::de::DeserializeOwned,
                {
                    const SCHEMA: ::core::option::Option<u64> =
                        ::core::option::Option::#schema;
                }
            };
        }
    }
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

/// Every reason why `input` cannot be stored: a serde attribute under which
/// postcard, which writes values by position and without names, could not give
/// the value back, or a conversion without a version.
pub(crate) fn wire_refusals(input: &DeriveInput) -> Vec<syn::Error> {
    describe(input, &SchemaTarget::wire(&TokenStream::new())).refusals
}
