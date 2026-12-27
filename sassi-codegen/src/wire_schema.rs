//! The schema of a type: a constant composed from the schemas of its fields.
//!
//! One walk over the type serves two stored forms. In the positional form
//! (postcard) it also finds the serde attributes under which a value could not
//! be read back. In the JSON form names travel with the values, so every serde
//! attribute is allowed and becomes part of the schema.

use proc_macro2::{Span, TokenStream, TokenTree};
use quote::{ToTokens, quote, quote_spanned};
use syn::{
    Attribute, Data, DeriveInput, Expr, Field, Fields, GenericArgument, GenericParam, Generics,
    Ident, LitStr, Meta, PathArguments, Token, Type, ext::IdentExt, parse::ParseStream,
    punctuated::Punctuated, spanned::Spanned, visit_mut, visit_mut::VisitMut,
};

use crate::wire_form::token_text;

/// Emit `impl WireSchema for T` for a struct or an enum.
///
/// `SCHEMA` covers the name of the type, the names, order and types of its
/// fields and variants, and its const parameters. The type of a field
/// contributes its own `WireSchema`, so a change anywhere below is seen. Where
/// that is not possible, `#[wire_schema(version = "...")]` on the field states a
/// version by hand.
///
/// A serde attribute that would make the postcard body unreadable or lose a
/// value makes the impl carry a bound that never holds: storing a type that
/// contains this one is a compile error that names the field.
pub fn generate_wire_schema_impl(input: &DeriveInput, sassi_path: &TokenStream) -> TokenStream {
    let target = SchemaTarget::wire(sassi_path);
    let body = schema_impl(input, &target);
    quote!(#sassi_path::__wire_form! { #body })
}

/// Emit an impl of a schema trait for a type stored as JSON text.
///
/// For macro crates that store JSON themselves. `trait_path` names a trait with
/// `const SCHEMA: u64`, `support` a module that exports `sassi::wire::schema` and
/// `sassi::wire::Itself`, and `attribute` the helper attribute that takes a
/// field's `version`. All serde attributes are part of the schema.
pub fn generate_json_schema_impl(
    input: &DeriveInput,
    trait_path: TokenStream,
    support: TokenStream,
    attribute: &'static str,
) -> TokenStream {
    let target = SchemaTarget {
        trait_path,
        support,
        attribute,
        positional: false,
    };
    schema_impl(input, &target)
}

pub(crate) struct SchemaTarget {
    trait_path: TokenStream,
    support: TokenStream,
    attribute: &'static str,
    positional: bool,
}

impl SchemaTarget {
    pub(crate) fn wire(sassi_path: &TokenStream) -> Self {
        Self {
            trait_path: quote!(#sassi_path::wire::WireSchema),
            support: quote!(#sassi_path::wire),
            attribute: "wire_schema",
            positional: true,
        }
    }
}

/// What the walk over a type found.
pub(crate) struct Description {
    /// `u64` expression for the fields and variants, without the type's name.
    pub(crate) contents: TokenStream,
    /// Types whose own schema `contents` uses.
    pub(crate) bounds: Vec<TokenStream>,
    /// Why the type cannot be stored.
    pub(crate) refusals: Vec<syn::Error>,
    /// Misused `version` attributes: errors wherever the type is used.
    pub(crate) errors: Vec<syn::Error>,
}

fn schema_impl(input: &DeriveInput, target: &SchemaTarget) -> TokenStream {
    let found = describe(input, target);
    if let Some(error) = compile_error(&found.errors) {
        return error;
    }
    schema_impl_for(input, target, &found)
}

pub(crate) fn compile_error(errors: &[syn::Error]) -> Option<TokenStream> {
    let errors: TokenStream = errors.iter().map(syn::Error::to_compile_error).collect();
    (!errors.is_empty()).then_some(errors)
}

pub(crate) fn schema_impl_for(
    input: &DeriveInput,
    target: &SchemaTarget,
    found: &Description,
) -> TokenStream {
    let SchemaTarget {
        trait_path,
        support,
        ..
    } = target;
    let ident = &input.ident;
    let name = ident.unraw().to_string();
    let (impl_generics, ty_generics, _) = input.generics.split_for_impl();
    // Every type a const parameter can have converts to `u128`.
    let constants = input.generics.const_params().map(|param| {
        let constant = &param.ident;
        quote!(#constant as u64, ((#constant as u128) >> 64) as u64)
    });
    let contents = &found.contents;
    let (refusal, bounds, schema) = match refusal(ident, &found.refusals) {
        Some((declaration, bound)) => (declaration, vec![bound], quote!(0)),
        None => (
            TokenStream::new(),
            found.bounds.clone(),
            quote!(#support::schema(#name, &[#(#constants,)* #contents])),
        ),
    };
    let clause = where_clause(&input.generics, &bounds);
    quote! {
        const _: () = {
            #refusal
            impl #impl_generics #trait_path for #ident #ty_generics #clause {
                const SCHEMA: u64 = #schema;
            }
        };
    }
}

fn where_clause(generics: &Generics, bounds: &[TokenStream]) -> TokenStream {
    let own = generics
        .where_clause
        .iter()
        .flat_map(|clause| clause.predicates.iter());
    quote!(where #(#own,)* #(#bounds,)*)
}

/// A trait nothing implements, whose message says why the type is refused, and
/// the bound that asks for it.
pub(crate) fn refusal(
    ident: &Ident,
    refusals: &[syn::Error],
) -> Option<(TokenStream, TokenStream)> {
    if refusals.is_empty() {
        return None;
    }
    let reasons: Vec<String> = refusals.iter().map(ToString::to_string).collect();
    let message = format!(
        "`{ident}` cannot be written to a cache backend or snapshot: {}",
        reasons.join("; ")
    );
    // The bound is on `()`: rustc shows a message only for a bound on another
    // type than the one being asked about. The `for<'a>` defers the check to the
    // use of the impl.
    Some((
        quote! {
            #[diagnostic::on_unimplemented(
                message = #message,
                label = "cannot be stored as it is"
            )]
            pub trait __ReadableFromTheWire {}
        },
        quote!(for<'__stored> (): __ReadableFromTheWire),
    ))
}

/// Serde attributes under which another type or function decides what is
/// stored.
const CONVERSIONS: [&str; 6] = [
    "into",
    "from",
    "try_from",
    "with",
    "serialize_with",
    "deserialize_with",
];

pub(crate) fn describe(input: &DeriveInput, target: &SchemaTarget) -> Description {
    let mut walk = Walk {
        target,
        own: &input.ident,
        generics: &input.generics,
        bounds: Vec::new(),
        refusals: Vec::new(),
        errors: Vec::new(),
    };
    let parts = walk.container(input);
    let support = &target.support;
    Description {
        contents: quote!(#support::schema("", &[#(#parts),*])),
        bounds: walk.bounds,
        refusals: walk.refusals,
        errors: walk.errors,
    }
}

struct Walk<'a> {
    target: &'a SchemaTarget,
    own: &'a Ident,
    generics: &'a Generics,
    bounds: Vec<TokenStream>,
    refusals: Vec<syn::Error>,
    errors: Vec<syn::Error>,
}

impl Walk<'_> {
    fn container(&mut self, input: &DeriveInput) -> Vec<TokenStream> {
        self.no_version(&input.attrs, ON_A_FIELD);
        if let Data::Enum(data) = &input.data {
            for variant in &data.variants {
                self.no_version(&variant.attrs, ON_A_FIELD);
            }
        }
        let metas = serde_metas(&input.attrs, &mut self.refusals);
        let mut parts = self.attributes(&metas);
        let into = find(&metas, "into");
        let from = find(&metas, "from").or_else(|| find(&metas, "try_from"));
        for meta in into.iter().chain(from.iter()) {
            match converted_type(meta) {
                Ok(ty) => parts.push(self.schema_of(&ty, "the converted type")),
                Err(err) => self.refusals.push(err),
            }
        }
        if into.is_some() && from.is_some() {
            // The fields do not shape the converted value.
            for field in all_fields(&input.data) {
                self.no_version(
                    &field.attrs,
                    "`into` and `from` replace the type's fields, so put the version on a field \
                     of the converted type",
                );
            }
            return parts;
        }
        if self.target.positional {
            if let Some(one) = into.or(from) {
                self.refuse(
                    one.span(),
                    "the type is converted on only one side; declare `into` together with \
                     `from` or `try_from`",
                );
            }
            for name in ["tag", "untagged"] {
                if let Some(meta) = find(&metas, name) {
                    self.refuse(
                        meta.span(),
                        &format!("the type has `serde({name})`, and the wire has no field names"),
                    );
                }
            }
        }
        match &input.data {
            Data::Struct(data) => parts.extend(self.fields(&data.fields, None, true)),
            Data::Enum(data) => {
                for variant in &data.variants {
                    let name = variant.ident.unraw().to_string();
                    let metas = serde_metas(&variant.attrs, &mut self.refusals);
                    self.variant_refusals(&name, &metas);
                    let mut inner = self.attributes(&metas);
                    let stored = !omitted(&metas);
                    inner.extend(self.fields(&variant.fields, Some(&name), stored));
                    parts.push(self.named(&name, &inner));
                }
            }
            Data::Union(data) => self.errors.push(syn::Error::new(
                data.union_token.span(),
                "a union has no serde form",
            )),
        }
        parts
    }

    fn variant_refusals(&mut self, name: &str, metas: &[Meta]) {
        let positional = [
            "skip",
            "skip_serializing",
            "skip_deserializing",
            "other",
            "untagged",
        ];
        if self.target.positional {
            for omit in positional {
                if let Some(meta) = find(metas, omit) {
                    self.refuse(
                        meta.span(),
                        &format!(
                            "variant `{name}` has `serde({omit})`, and the wire has only the \
                             variant's position"
                        ),
                    );
                }
            }
        }
        for with in ["with", "serialize_with", "deserialize_with"] {
            if let Some(meta) = find(metas, with) {
                let attribute = self.target.attribute;
                self.refuse(
                    meta.span(),
                    &format!(
                        "variant `{name}` has `serde({with})`, and that code decides what is \
                         stored; put `{with}` on its field with \
                         `#[{attribute}(version = \"1\")]` instead"
                    ),
                );
            }
        }
    }

    fn fields(&mut self, fields: &Fields, variant: Option<&str>, stored: bool) -> Vec<TokenStream> {
        let mut parts = Vec::new();
        for (at, field) in fields.iter().enumerate() {
            let name = field
                .ident
                .as_ref()
                .map_or_else(|| at.to_string(), |ident| ident.unraw().to_string());
            let place = match variant {
                Some(variant) => format!("field `{name}` of variant `{variant}`"),
                None => format!("field `{name}`"),
            };
            let metas = serde_metas(&field.attrs, &mut self.refusals);
            let refused = self.target.positional && self.field_refusals(&place, &metas);
            let stored = stored && !omitted(&metas);
            if !stored {
                self.no_version(
                    &field.attrs,
                    "the field is not stored, so remove the version",
                );
            }
            let version = match version(&field.attrs, self.target.attribute) {
                Ok(version) => version,
                Err(err) => {
                    self.errors.push(err);
                    continue;
                }
            };
            let mut inner = self.attributes(&metas);
            let converted = ["with", "serialize_with", "deserialize_with"]
                .into_iter()
                .find_map(|name| find(&metas, name).map(|meta| (name, meta)));
            if refused || !stored {
                // Refused above, or not stored at all.
            } else if let Some(version) = version {
                let ty = &field.ty;
                inner.push(self.named(&version, &[]));
                inner.push(self.named(&token_text(quote!(#ty)), &[]));
                // The version stands for the type, not for what fills its
                // parameters here.
                let used = self
                    .generics
                    .type_params()
                    .map(|param| &param.ident)
                    .filter(|param| mentions(quote!(#ty), param));
                for param in used {
                    inner.push(self.schema_of(&syn::parse_quote!(#param), &place));
                }
            } else if let Some((with, meta)) = converted {
                let attribute = self.target.attribute;
                self.refuse(
                    meta.span(),
                    &format!(
                        "{place} has `serde({with})`, and that code decides what is stored; add \
                         `#[{attribute}(version = \"1\")]` to the field and change the version \
                         when the stored form changes"
                    ),
                );
            } else {
                inner.push(self.schema_of(&field.ty, &place));
            }
            parts.push(self.named(&name, &inner));
        }
        parts
    }

    /// Serde attributes that lose or shift a value stored by position.
    fn field_refusals(&mut self, place: &str, metas: &[Meta]) -> bool {
        let before = self.refusals.len();
        for omit in ["skip", "skip_serializing", "skip_deserializing"] {
            if let Some(meta) = find(metas, omit) {
                self.refuse(
                    meta.span(),
                    &format!("{place} has `serde({omit})`, so its value would be lost"),
                );
            }
        }
        if let Some(meta) = find(metas, "skip_serializing_if") {
            self.refuse(
                meta.span(),
                &format!(
                    "{place} has `serde(skip_serializing_if)`, and the wire has no place for a \
                     missing field; remove the attribute, or cache a separate type"
                ),
            );
        }
        if let Some(meta) = find(metas, "flatten") {
            self.refuse(
                meta.span(),
                &format!("{place} has `serde(flatten)`, and the wire has no field names"),
            );
        }
        let pair = ["serialize_with", "deserialize_with"];
        if let [Some(meta), None] | [None, Some(meta)] = pair.map(|name| find(metas, name)) {
            let (one, other) = if meta.path().is_ident(pair[0]) {
                (pair[0], pair[1])
            } else {
                (pair[1], pair[0])
            };
            self.refuse(
                meta.span(),
                &format!("{place} has `serde({one})` without a matching `{other}`"),
            );
        }
        self.refusals.len() > before
    }

    /// Reports a version among `attrs`, where it would be ignored.
    fn no_version(&mut self, attrs: &[Attribute], why: &str) {
        let attribute = self.target.attribute;
        for attr in attrs.iter().filter(|attr| attr.path().is_ident(attribute)) {
            self.errors.push(syn::Error::new_spanned(
                &attr.meta,
                format!("`#[{attribute}(...)]` has no effect here: {why}"),
            ));
        }
    }

    fn refuse(&mut self, span: Span, why: &str) {
        self.refusals.push(syn::Error::new(span, why));
    }

    /// The serde attributes that shape what is stored, as text.
    fn attributes(&self, metas: &[Meta]) -> Vec<TokenStream> {
        metas
            .iter()
            .filter(|meta| {
                !self.target.positional || CONVERSIONS.iter().any(|name| meta.path().is_ident(name))
            })
            .map(|meta| self.named(&token_text(quote!(#meta)), &[]))
            .collect()
    }

    fn named(&self, name: &str, parts: &[TokenStream]) -> TokenStream {
        let support = &self.target.support;
        quote!(#support::schema(#name, &[#(#parts),*]))
    }

    /// The schema a type declares, and the bound that it does. The type being
    /// described is replaced by a stand-in, or the constant would need itself.
    fn schema_of(&mut self, ty: &Type, place: &str) -> TokenStream {
        let SchemaTarget {
            trait_path,
            support,
            ..
        } = self.target;
        let mut ty = ty.clone();
        let name = self.own.unraw().to_string();
        let mut recursion = Recursion {
            own: self.own,
            generics: self.generics,
            itself: quote!(#support::Itself<{ #support::schema(#name, &[]) }>),
            other_arguments: None,
        };
        recursion.visit_type_mut(&mut ty);
        if let Some(span) = recursion.other_arguments {
            let attribute = self.target.attribute;
            self.refuse(
                span,
                &format!(
                    "{place} contains `{name}` itself with other type arguments, and the schema \
                     of one would need the other; add `#[{attribute}(version = \"1\")]` to the \
                     field and change the version when `{name}` changes"
                ),
            );
            return quote!(0);
        }
        self.bounds
            .push(quote_spanned!(ty.span()=> for<'__stored> #ty: #trait_path));
        quote!(<#ty as #trait_path>::SCHEMA)
    }
}

const ON_A_FIELD: &str = "put the version on a field";

fn all_fields(data: &Data) -> Vec<&Field> {
    match data {
        Data::Struct(data) => data.fields.iter().collect(),
        Data::Enum(data) => data.variants.iter().flat_map(|v| &v.fields).collect(),
        Data::Union(data) => data.fields.named.iter().collect(),
    }
}

/// Whether serde neither writes nor reads the field or variant.
fn omitted(metas: &[Meta]) -> bool {
    find(metas, "skip").is_some()
        || (find(metas, "skip_serializing").is_some()
            && find(metas, "skip_deserializing").is_some())
}

/// Whether `tokens` contain the name.
fn mentions(tokens: TokenStream, name: &Ident) -> bool {
    tokens.into_iter().any(|token| match token {
        TokenTree::Group(group) => mentions(group.stream(), name),
        TokenTree::Ident(ident) => ident == *name,
        _ => false,
    })
}

/// Whether `arguments` are the parameters of `generics`, in order. Lifetimes are
/// left out: they do not change what is stored. A type that relies on a default
/// argument does not match.
fn own_arguments(arguments: &PathArguments, generics: &Generics) -> bool {
    let given: Vec<String> = match arguments {
        PathArguments::None => Vec::new(),
        PathArguments::AngleBracketed(list) => list
            .args
            .iter()
            .filter(|argument| !matches!(argument, GenericArgument::Lifetime(_)))
            .map(|argument| match argument {
                GenericArgument::Const(Expr::Block(block)) if block.label.is_none() => {
                    let statements = &block.block.stmts;
                    token_text(quote!(#(#statements)*))
                }
                argument => token_text(quote!(#argument)),
            })
            .collect(),
        PathArguments::Parenthesized(_) => return false,
    };
    let own: Vec<String> = generics
        .params
        .iter()
        .filter_map(|param| match param {
            GenericParam::Type(param) => Some(param.ident.to_string()),
            GenericParam::Const(param) => Some(param.ident.to_string()),
            GenericParam::Lifetime(_) => None,
        })
        .collect();
    given == own
}

/// Replaces the type being described by a stand-in.
struct Recursion<'a> {
    own: &'a Ident,
    generics: &'a Generics,
    itself: TokenStream,
    /// Where the type appears with arguments that make it another type.
    other_arguments: Option<Span>,
}

impl VisitMut for Recursion<'_> {
    fn visit_type_mut(&mut self, ty: &mut Type) {
        if let Type::Path(path) = ty
            && path.qself.is_none()
            && path.path.leading_colon.is_none()
            && let [only] = path.path.segments.iter().collect::<Vec<_>>()[..]
            && (only.ident == "Self" || only.ident == *self.own)
        {
            if only.ident == "Self" || own_arguments(&only.arguments, self.generics) {
                *ty = Type::Verbatim(self.itself.clone());
            } else {
                self.other_arguments = Some(only.span());
            }
            return;
        }
        visit_mut::visit_type_mut(self, ty);
    }
}

fn find<'m>(metas: &'m [Meta], name: &str) -> Option<&'m Meta> {
    metas.iter().find(|meta| meta.path().is_ident(name))
}

/// The type named in `into = "Dto"`.
fn converted_type(meta: &Meta) -> syn::Result<Type> {
    let value = &meta.require_name_value()?.value;
    syn::parse2::<LitStr>(value.to_token_stream())?.parse()
}

/// `version` of `#[wire_schema(version = "...")]` on a field.
fn version(attrs: &[Attribute], attribute: &str) -> syn::Result<Option<String>> {
    let mut found = None;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident(attribute)) {
        attr.parse_nested_meta(|meta| {
            if !meta.path.is_ident("version") {
                return Err(meta.error("expected `version = \"...\"`"));
            }
            let text: LitStr = meta.value()?.parse()?;
            if text.value().is_empty() {
                return Err(syn::Error::new(text.span(), "`version` is empty"));
            }
            if found.replace(text.value()).is_some() {
                return Err(meta.error("`version` is given twice"));
            }
            Ok(())
        })?;
        if found.is_none() {
            return Err(syn::Error::new(attr.span(), "expected `version = \"...\"`"));
        }
    }
    Ok(found)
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
