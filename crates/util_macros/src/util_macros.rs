#![cfg_attr(not(target_os = "windows"), allow(unused))]

use proc_macro::TokenStream;
use quote::{ToTokens, quote};
use syn::{ItemFn, LitStr, parse_macro_input, parse_quote};

#[proc_macro]
pub fn path(input: TokenStream) -> TokenStream {
    let path = parse_macro_input!(input as LitStr);
    let path = path.value();
    TokenStream::from(quote! { #path })
}

#[proc_macro]
pub fn uri(input: TokenStream) -> TokenStream {
    let uri = parse_macro_input!(input as LitStr);
    let uri = uri.value();
    TokenStream::from(quote! { #uri })
}

#[proc_macro]
pub fn line_endings(input: TokenStream) -> TokenStream {
    let text = parse_macro_input!(input as LitStr);
    let text = text.value();
    TokenStream::from(quote! { #text })
}

#[proc_macro_attribute]
pub fn perf(_our_attr: TokenStream, input: TokenStream) -> TokenStream {
    let ItemFn {
        attrs: mut attrs_main,
        vis,
        sig,
        block,
    } = parse_macro_input!(input as ItemFn);
    if !attrs_main
        .iter()
        .any(|a| Some(&parse_quote!(test)) == a.path().segments.last())
    {
        attrs_main.push(parse_quote!(#[test]));
    }
    attrs_main.push(parse_quote!(#[allow(non_snake_case)]));

    TokenStream::from(
        ItemFn {
            attrs: attrs_main,
            vis,
            sig,
            block,
        }
        .into_token_stream(),
    )
}
