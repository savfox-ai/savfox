use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::quote;
use syn::{
    Attribute, Data, DataEnum, DataStruct, DeriveInput, Field, Fields, Ident, LitStr, Type,
    parse_macro_input,
};

#[proc_macro_derive(ExperimentalApi, attributes(experimental))]
pub fn derive_experimental_api(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand(input: &DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    reject_unsupported(&input.attrs)?;
    match &input.data {
        Data::Struct(data) => derive_for_struct(input, data),
        Data::Enum(data) => derive_for_enum(input, data),
        Data::Union(_) => Err(syn::Error::new_spanned(
            &input.ident,
            "ExperimentalApi does not support unions",
        )),
    }
}

fn derive_for_struct(
    input: &DeriveInput,
    data: &DataStruct,
) -> syn::Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let type_name_lit = LitStr::new(&name.to_string(), Span::call_site());

    let (checks, experimental_fields, registrations) = match &data.fields {
        Fields::Named(named) => {
            let mut checks = Vec::new();
            let mut experimental_fields = Vec::new();
            let mut registrations = Vec::new();
            for field in &named.named {
                let reason = experimental_reason(&field.attrs)?;
                if let Some(reason) = reason {
                    let expr = experimental_presence_expr(field, false);
                    checks.push(quote! {
                        if #expr {
                            return Some(#reason);
                        }
                    });

                    {
                        let field_name_lit = field_serialized_name(input, field)?;
                        experimental_fields.push(quote! {
                            crate::experimental_api::ExperimentalField {
                                type_name: #type_name_lit,
                                field_name: #field_name_lit,
                                reason: #reason,
                            }
                        });
                        registrations.push(quote! {
                            ::inventory::submit! {
                                crate::experimental_api::ExperimentalField {
                                    type_name: #type_name_lit,
                                    field_name: #field_name_lit,
                                    reason: #reason,
                                }
                            }
                        });
                    }
                }
            }
            (checks, experimental_fields, registrations)
        }
        Fields::Unnamed(unnamed) => {
            let mut checks = Vec::new();
            let mut experimental_fields = Vec::new();
            let mut registrations = Vec::new();
            for (index, field) in unnamed.unnamed.iter().enumerate() {
                let reason = experimental_reason(&field.attrs)?;
                if let Some(reason) = reason {
                    let expr = index_presence_expr(index, &field.ty);
                    checks.push(quote! {
                        if #expr {
                            return Some(#reason);
                        }
                    });

                    let field_name_lit = LitStr::new(&index.to_string(), Span::call_site());
                    experimental_fields.push(quote! {
                        crate::experimental_api::ExperimentalField {
                            type_name: #type_name_lit,
                            field_name: #field_name_lit,
                            reason: #reason,
                        }
                    });
                    registrations.push(quote! {
                        ::inventory::submit! {
                            crate::experimental_api::ExperimentalField {
                                type_name: #type_name_lit,
                                field_name: #field_name_lit,
                                reason: #reason,
                            }
                        }
                    });
                }
            }
            (checks, experimental_fields, registrations)
        }
        Fields::Unit => (Vec::new(), Vec::new(), Vec::new()),
    };

    let checks = if checks.is_empty() {
        quote! { None }
    } else {
        quote! {
            #(#checks)*
            None
        }
    };

    let experimental_fields = if experimental_fields.is_empty() {
        quote! { &[] }
    } else {
        quote! { &[ #(#experimental_fields,)* ] }
    };

    let expanded = quote! {
        #(#registrations)*

        impl #name {
            pub(crate) const EXPERIMENTAL_FIELDS: &'static [crate::experimental_api::ExperimentalField] =
                #experimental_fields;
        }

        impl crate::experimental_api::ExperimentalApi for #name {
            fn experimental_reason(&self) -> Option<&'static str> {
                #checks
            }
        }
    };
    Ok(expanded)
}

fn derive_for_enum(input: &DeriveInput, data: &DataEnum) -> syn::Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let mut match_arms = Vec::new();

    for variant in &data.variants {
        for field in &variant.fields {
            reject_unsupported(&field.attrs)?;
        }
        let variant_name = &variant.ident;
        let pattern = match &variant.fields {
            Fields::Named(_) => quote!(Self::#variant_name { .. }),
            Fields::Unnamed(_) => quote!(Self::#variant_name ( .. )),
            Fields::Unit => quote!(Self::#variant_name),
        };
        let reason = experimental_reason(&variant.attrs)?;
        if let Some(reason) = reason {
            match_arms.push(quote! {
                #pattern => Some(#reason),
            });
        } else {
            match_arms.push(quote! {
                #pattern => None,
            });
        }
    }

    let expanded = quote! {
        impl crate::experimental_api::ExperimentalApi for #name {
            fn experimental_reason(&self) -> Option<&'static str> {
                match self {
                    #(#match_arms)*
                }
            }
        }
    };
    Ok(expanded)
}

fn reject_unsupported(attrs: &[Attribute]) -> syn::Result<()> {
    if let Some(reason) = experimental_reason(attrs)? {
        return Err(syn::Error::new_spanned(
            reason,
            "expected experimental on a struct field or enum variant",
        ));
    }
    Ok(())
}

fn experimental_reason(attrs: &[Attribute]) -> syn::Result<Option<LitStr>> {
    let mut reason = None;
    for attr in attrs
        .iter()
        .filter(|attr| attr.path().is_ident("experimental"))
    {
        if reason.is_some() {
            return Err(syn::Error::new_spanned(
                attr,
                "duplicate experimental annotation",
            ));
        }
        let literal = attr.parse_args::<LitStr>()?;
        if literal.value().trim().is_empty() {
            return Err(syn::Error::new_spanned(
                literal,
                "expected a non-empty experimental reason",
            ));
        }
        reason = Some(literal);
    }
    Ok(reason)
}

// Match serde's serialization direction, ignoring deserialize-only renames.
fn serialization_name(attrs: &[Attribute], key: &str) -> syn::Result<Option<LitStr>> {
    use syn::punctuated::Punctuated;
    use syn::{Meta, Token};
    let parse = Punctuated::<Meta, Token![,]>::parse_terminated;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
        for meta in attr.parse_args_with(parse)? {
            if !meta.path().is_ident(key) {
                continue;
            }
            let item = match meta {
                Meta::List(list) => {
                    let Some(item) = list
                        .parse_args_with(parse)?
                        .into_iter()
                        .find(|arg| arg.path().is_ident("serialize"))
                    else {
                        continue;
                    };
                    item
                }
                item => item,
            };
            let Meta::NameValue(pair) = item else {
                return Err(syn::Error::new_spanned(item, "expected serde name"));
            };
            let expr = pair.value;
            return syn::parse2(quote!(#expr)).map(Some);
        }
    }
    Ok(None)
}

fn field_serialized_name(input: &DeriveInput, field: &Field) -> syn::Result<LitStr> {
    use syn::ext::IdentExt;
    if let Some(rename) = serialization_name(&field.attrs, "rename")? {
        return Ok(rename);
    }
    let ident = field
        .ident
        .as_ref()
        .ok_or_else(|| syn::Error::new_spanned(field, "expected a named field"))?;
    let mut name = ident.unraw().to_string();
    if let Some(rule) = serialization_name(&input.attrs, "rename_all")? {
        match rule.value().as_str() {
            "camelCase" => name = snake_to_camel(&name),
            "snake_case" | "lowercase" => {}
            _ => {
                return Err(syn::Error::new_spanned(
                    rule,
                    "add an explicit serde rename to the experimental field for this rename_all rule",
                ));
            }
        }
    }
    Ok(LitStr::new(&name, ident.span()))
}

fn snake_to_camel(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut upper = false;
    for ch in s.chars() {
        if ch == '_' {
            upper = true;
            continue;
        }
        if upper {
            out.push(ch.to_ascii_uppercase());
            upper = false;
        } else {
            out.push(ch);
        }
    }
    out
}

fn experimental_presence_expr(
    field: &Field,
    tuple_struct: bool,
) -> Option<proc_macro2::TokenStream> {
    if tuple_struct {
        return None;
    }
    let ident = field.ident.as_ref()?;
    Some(presence_expr_for_access(quote!(self.#ident), &field.ty))
}

fn index_presence_expr(index: usize, ty: &Type) -> proc_macro2::TokenStream {
    let index = syn::Index::from(index);
    presence_expr_for_access(quote!(self.#index), ty)
}

fn presence_expr_for_access(
    access: proc_macro2::TokenStream,
    ty: &Type,
) -> proc_macro2::TokenStream {
    if let Some(inner) = option_inner(ty) {
        let inner_expr = presence_expr_for_ref(quote!(value), inner);
        return quote! {
            #access.as_ref().is_some_and(|value| #inner_expr)
        };
    }
    if is_vec_like(ty) || is_map_like(ty) {
        return quote! { !#access.is_empty() };
    }
    if is_bool(ty) {
        return quote! { #access };
    }
    quote! { true }
}

fn presence_expr_for_ref(access: proc_macro2::TokenStream, ty: &Type) -> proc_macro2::TokenStream {
    if let Some(inner) = option_inner(ty) {
        let inner_expr = presence_expr_for_ref(quote!(value), inner);
        return quote! {
            #access.as_ref().is_some_and(|value| #inner_expr)
        };
    }
    if is_vec_like(ty) || is_map_like(ty) {
        return quote! { !#access.is_empty() };
    }
    if is_bool(ty) {
        return quote! { *#access };
    }
    quote! { true }
}

fn option_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(type_path) = ty else {
        return None;
    };
    let segment = type_path.path.segments.last()?;
    if segment.ident != "Option" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    args.args.iter().find_map(|arg| match arg {
        syn::GenericArgument::Type(inner) => Some(inner),
        _ => None,
    })
}

fn is_vec_like(ty: &Type) -> bool {
    type_last_ident(ty).is_some_and(|ident| ident == "Vec")
}

fn is_map_like(ty: &Type) -> bool {
    type_last_ident(ty).is_some_and(|ident| ident == "HashMap" || ident == "BTreeMap")
}

fn is_bool(ty: &Type) -> bool {
    type_last_ident(ty).is_some_and(|ident| ident == "bool")
}

fn type_last_ident(ty: &Type) -> Option<Ident> {
    let Type::Path(type_path) = ty else {
        return None;
    };
    type_path.path.segments.last().map(|seg| seg.ident.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_experimental_attributes_produce_compile_errors() {
        for input in [
            syn::parse_quote!(
                struct S {
                    #[experimental(42)]
                    field: bool,
                }
            ),
            syn::parse_quote!(
                struct S(#[experimental()] bool);
            ),
            syn::parse_quote!(
                enum E {
                    #[experimental(" ")]
                    V,
                }
            ),
            syn::parse_quote!(
                enum E {
                    #[experimental("x")]
                    #[experimental("y")]
                    V,
                }
            ),
            syn::parse_quote!(
                enum E {
                    V(#[experimental("x")] bool),
                }
            ),
        ] {
            assert!(expand(&input).is_err());
        }
    }

    #[test]
    fn registration_uses_serde_serialization_names() -> syn::Result<()> {
        let input = syn::parse_quote! {
            #[serde(rename_all = "camelCase")]
            struct S {
                #[experimental("a")] first_field: bool,
                #[experimental("b")] #[serde(rename = "second")] second_field: bool,
                #[experimental("c")] #[serde(rename(serialize = "third", deserialize = "ignore"))] third_field: bool,
            }
        };
        let tokens = expand(&input)?.to_string();
        for name in ["firstField", "second", "third"] {
            assert_eq!(tokens.matches(&format!("\"{name}\"")).count(), 2);
        }
        Ok(())
    }
}
