//! The macros of tca-rs. They are documented where tca-rs exports them.

use proc_macro::TokenStream;
use quote::quote;
use syn::{Fields, Item, Type, parse_macro_input, parse_quote};

/// Keeps every field of a struct in a `tca::Tracked`.
///
/// See `tca::state`.
#[proc_macro_attribute]
pub fn state(arguments: TokenStream, item: TokenStream) -> TokenStream {
    if !arguments.is_empty() {
        let arguments = proc_macro2::TokenStream::from(arguments);
        return syn::Error::new_spanned(arguments, "`state` takes no arguments")
            .to_compile_error()
            .into();
    }
    let Item::Struct(mut item) = parse_macro_input!(item as Item) else {
        return syn::Error::new(
            proc_macro2::Span::call_site(),
            "`state` is for a struct: the fields of a struct are what it tracks",
        )
        .to_compile_error()
        .into();
    };

    let fields = match &mut item.fields {
        Fields::Named(fields) => Some(&mut fields.named),
        Fields::Unnamed(fields) => Some(&mut fields.unnamed),
        Fields::Unit => None,
    };
    for field in fields.into_iter().flatten() {
        let marked = field.attrs.len();
        field
            .attrs
            .retain(|attr| !attr.path().is_ident("untracked"));
        let untracked = field.attrs.len() != marked;
        if untracked || is_tracked(&field.ty) {
            continue;
        }
        let ty = &field.ty;
        field.ty = parse_quote!(::tca::Tracked<#ty>);
    }

    quote!(#item).into()
}

/// Whether a field was written as a `Tracked` already.
fn is_tracked(ty: &Type) -> bool {
    let Type::Path(path) = ty else {
        return false;
    };
    path.path
        .segments
        .last()
        .is_some_and(|last| last.ident == "Tracked")
}
