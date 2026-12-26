//! [`generate_cacheable_impl`] — emits `impl Cacheable for T`, including
//! the `id()` extractor and the `fields()` constructor wired to real
//! extractors. Both methods are required by the trait so generic code
//! over `T: Cacheable` can call them without knowing the concrete type.

use proc_macro2::TokenStream;
use quote::{format_ident, quote, quote_spanned};
use syn::{Data, DeriveInput, Field, Fields, spanned::Spanned};

use crate::derive_options::{CacheableDeriveOptions, CacheableFieldsMode};
use crate::wire_form::wire_refusals;

/// Emit `impl Cacheable for T`:
///
/// 1. `type Id` — set to the type of the field literally named `id`.
/// 2. `type Fields` — set to `{Name}Fields` by default, or to the
///    external field companion named by [`CacheableFieldsMode::External`].
/// 3. `fn cache_type_name()` — returns either `#[cacheable(type_name = "...")]`
///    or `std::any::type_name::<Self>()`.
/// 4. `fn id(&self) -> Self::Id` — clones `self.id`.
/// 5. `fn fields() -> Self::Fields` — constructs the companion with
///    every accessor wired to its real extractor. Required as a trait
///    method (rather than inherent) so generic code can call
///    `T::fields()` without knowing the concrete type.
pub fn generate_cacheable_impl(
    input: &DeriveInput,
    options: &CacheableDeriveOptions,
    sassi_path: &TokenStream,
) -> Result<TokenStream, syn::Error> {
    let struct_name = &input.ident;
    let fields_name = format_ident!("{}Fields", struct_name);

    let named = match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(named) => &named.named,
            _ => {
                return Err(syn::Error::new_spanned(
                    struct_name,
                    "Cacheable: only named-field structs are supported",
                ));
            }
        },
        _ => {
            return Err(syn::Error::new_spanned(
                struct_name,
                "Cacheable: only structs are supported (no enums or unions)",
            ));
        }
    };

    let id_field = find_id_field(named, struct_name)?;
    let id_ty = &id_field.ty;
    let cache_type_name = if let Some(type_name) = &options.type_name {
        let type_name = syn::LitStr::new(&type_name.value, type_name.span);
        quote! { #type_name }
    } else {
        quote! { std::any::type_name::<Self>() }
    };

    let (fields_type, fields_constructor) = match &options.fields {
        CacheableFieldsMode::Generated => {
            // For each declared field, emit `name: Field::new("name", |s| &s.name)`.
            let field_constructors = named.iter().map(|f| {
                let name = f.ident.as_ref().unwrap();
                let name_str = name.to_string();
                quote! {
                    #name: #sassi_path::Field::new(#name_str, |s| &s.#name)
                }
            });

            (
                quote! { #fields_name },
                quote! {
                    #fields_name {
                        #(#field_constructors,)*
                    }
                },
            )
        }
        CacheableFieldsMode::External {
            type_path,
            constructor,
        } => (quote! { #type_path }, quote! { #constructor }),
    };

    Ok(quote! {
        impl #sassi_path::Cacheable for #struct_name {
            type Id = #id_ty;
            type Fields = #fields_type;

            fn cache_type_name() -> &'static str {
                #cache_type_name
            }

            fn id(&self) -> Self::Id {
                ::core::clone::Clone::clone(&self.id)
            }

            fn fields() -> Self::Fields {
                #fields_constructor
            }
        }
    })
}

/// Emit `impl DeltaSyncCacheable for T` when the derive input requests
/// `#[cacheable(watermark_field = "...")]`.
///
/// When no watermark field is configured, this returns an empty
/// token stream so ordinary `#[derive(Cacheable)]` users do not opt in
/// to delta-sync contracts accidentally.
pub fn generate_delta_sync_cacheable_impl(
    input: &DeriveInput,
    options: &CacheableDeriveOptions,
    sassi_path: &TokenStream,
) -> Result<TokenStream, syn::Error> {
    let Some(watermark) = &options.watermark_field else {
        return Ok(TokenStream::new());
    };

    let struct_name = &input.ident;
    let named = named_fields(input, struct_name)?;
    let watermark_field = named
        .iter()
        .find(|f| {
            f.ident
                .as_ref()
                .map(|ident| ident == &watermark.name)
                .unwrap_or(false)
        })
        .ok_or_else(|| {
            syn::Error::new(
                watermark.span,
                format!(
                    "Cacheable: watermark_field `{}` does not name a field on `{}`",
                    watermark.name, struct_name
                ),
            )
        })?;

    let watermark_ident = watermark_field.ident.as_ref().unwrap();
    let watermark_ty = &watermark_field.ty;

    Ok(quote! {
        impl #sassi_path::DeltaSyncCacheable for #struct_name {
            type Watermark = #watermark_ty;

            fn watermark(&self) -> Self::Watermark {
                ::core::clone::Clone::clone(&self.#watermark_ident)
            }
        }
    })
}

/// Emit `impl WirePortable for T` and compile-time component assertions when
/// the derive input requests `#[cacheable(wire_portable)]`.
pub fn generate_wire_portable_impl(
    input: &DeriveInput,
    options: &CacheableDeriveOptions,
    sassi_path: &TokenStream,
) -> Result<TokenStream, syn::Error> {
    let Some(wire_portable) = &options.wire_portable else {
        return Ok(TokenStream::new());
    };

    if let Some(refusals) = wire_refusals(input).into_iter().reduce(|mut all, next| {
        all.combine(next);
        all
    }) {
        return Err(refusals);
    }

    let struct_name = &input.ident;
    let named = named_fields(input, struct_name)?;
    let field_asserts = named.iter().map(|field| {
        let ty = &field.ty;
        quote_spanned! {ty.span()=>
            __sassi_assert_wire_component::<#ty>();
        }
    });
    let id_assert = quote_spanned! {wire_portable.span=>
        __sassi_assert_wire_component::<<#struct_name as #sassi_path::Cacheable>::Id>();
    };

    Ok(quote! {
        const _: () = {
            const fn __sassi_assert_wire_component<T>()
            where
                T: #sassi_path::wire::SassiWire,
            {
            }

            #id_assert
            #(#field_asserts)*
        };

        impl #sassi_path::wire::WirePortable for #struct_name {}
    })
}

/// Find the field named literally `id`. v0.2 will accept
/// `#[cacheable(id)]` on a custom-named field; for v0.1 the rule is
/// "your struct has a field called `id`."
fn find_id_field<'a>(
    fields: &'a syn::punctuated::Punctuated<Field, syn::Token![,]>,
    struct_name: &syn::Ident,
) -> Result<&'a Field, syn::Error> {
    fields
        .iter()
        .find(|f| f.ident.as_ref().map(|i| i == "id").unwrap_or(false))
        .ok_or_else(|| {
            syn::Error::new_spanned(
                struct_name,
                "Cacheable: requires a field literally named `id` (v0.2 will support \
                 `#[cacheable(id)]` for custom names)",
            )
        })
}

fn named_fields<'a>(
    input: &'a DeriveInput,
    struct_name: &syn::Ident,
) -> Result<&'a syn::punctuated::Punctuated<Field, syn::Token![,]>, syn::Error> {
    match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(named) => Ok(&named.named),
            _ => Err(syn::Error::new_spanned(
                struct_name,
                "Cacheable: only named-field structs are supported",
            )),
        },
        _ => Err(syn::Error::new_spanned(
            struct_name,
            "Cacheable: only structs are supported (no enums or unions)",
        )),
    }
}
