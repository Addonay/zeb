mod derive_register_component;
mod dynamic_spacing;
mod settings;
mod sqlez;
mod util;

use proc_macro::TokenStream;

#[proc_macro]
pub fn derive_dynamic_spacing(input: TokenStream) -> TokenStream {
    dynamic_spacing::derive_spacing(input)
}

#[proc_macro_derive(RegisterComponent)]
pub fn derive_register_component(input: TokenStream) -> TokenStream {
    derive_register_component::derive_register_component(input)
}

#[proc_macro]
pub fn sql(tokens: TokenStream) -> TokenStream {
    sqlez::sql(tokens)
}

#[proc_macro_derive(MergeFrom)]
pub fn derive_merge_from(input: TokenStream) -> TokenStream {
    settings::derive_merge_from(input)
}

#[proc_macro_derive(RegisterSetting)]
pub fn derive_register_setting(input: TokenStream) -> TokenStream {
    settings::derive_register_setting(input)
}

#[proc_macro_attribute]
pub fn with_fallible_options(args: TokenStream, input: TokenStream) -> TokenStream {
    settings::with_fallible_options(args, input)
}

#[proc_macro]
pub fn path(input: TokenStream) -> TokenStream {
    util::path(input)
}

#[proc_macro]
pub fn uri(input: TokenStream) -> TokenStream {
    util::uri(input)
}

#[proc_macro]
pub fn line_endings(input: TokenStream) -> TokenStream {
    util::line_endings(input)
}

#[proc_macro_attribute]
pub fn perf(our_attr: TokenStream, input: TokenStream) -> TokenStream {
    util::perf(our_attr, input)
}

#[proc_macro_attribute]
pub fn instrument(_attr: TokenStream, item: TokenStream) -> TokenStream {
    item
}
