use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::quote;
use syn::{
    Attribute, GenericArgument, ImplItem, ItemFn, ItemImpl, LitStr, Pat, PatType, PathArguments,
    Type, TypeReference, TypeSlice, parse_macro_input,
};

/// The crate path to use for koilang types.
/// When used inside the `koilang` library crate itself (including unit tests),
/// emit `crate`; in integration tests and external crates, emit `::koilang`.
fn koilang_crate() -> proc_macro2::TokenStream {
    let crate_name = std::env::var("CARGO_CRATE_NAME").unwrap_or_default();
    if crate_name == "koilang" {
        quote!(crate)
    } else {
        quote!(::koilang)
    }
}

/// Parsed options from the `#[command]` attribute.
struct CommandOptions {
    name: String,
    allow_int_to_float: bool,
    fallback: bool,
}

fn parse_command_options(attrs: &[Attribute], default_name: &str) -> syn::Result<CommandOptions> {
    let mut name = default_name.to_string();
    let mut has_explicit_name = false;
    let mut allow_int_to_float = false;
    let mut fallback = false;

    for attr in attrs {
        if !attr.path().is_ident("command") {
            continue;
        }
        if matches!(attr.meta, syn::Meta::Path(_)) {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let value = meta.value()?;
                let lit: LitStr = value.parse()?;
                name = lit.value();
                has_explicit_name = true;
                Ok(())
            } else if meta.path.is_ident("allow_int_to_float") {
                allow_int_to_float = true;
                Ok(())
            } else if meta.path.is_ident("fallback") {
                fallback = true;
                Ok(())
            } else {
                Err(meta.error(
                    "unsupported #[command] option; expected `name = \"...\"`, `allow_int_to_float`, or `fallback`",
                ))
            }
        })?;
    }

    if fallback && has_explicit_name {
        return Err(syn::Error::new(
            Span::call_site(),
            "#[command(fallback)] cannot be combined with `name = \"...\"`",
        ));
    }

    Ok(CommandOptions {
        name,
        allow_int_to_float,
        fallback,
    })
}

fn has_command_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| attr.path().is_ident("command"))
}

struct ParamAttrs {
    kwarg_only: bool,
    kwarg_alias: Option<String>,
    is_rest: bool,
}

fn parse_and_strip_param_attrs(attrs: &mut Vec<Attribute>) -> syn::Result<ParamAttrs> {
    let mut kwarg_only = false;
    let mut kwarg_alias = None;
    let mut is_rest = false;

    for attr in attrs.iter() {
        if attr.path().is_ident("kwarg") {
            kwarg_only = true;
            if !matches!(attr.meta, syn::Meta::Path(_)) {
                attr.parse_nested_meta(|meta| {
                    if meta.path.is_ident("name") {
                        let value = meta.value()?;
                        let lit: LitStr = value.parse()?;
                        kwarg_alias = Some(lit.value());
                        Ok(())
                    } else {
                        Err(meta.error("unsupported #[kwarg] option; expected `name = \"...\"`"))
                    }
                })?;
            }
        } else if attr.path().is_ident("rest") {
            is_rest = true;
        }
    }

    if kwarg_only && is_rest {
        return Err(syn::Error::new(
            Span::call_site(),
            "parameter cannot have both #[kwarg] and #[rest]",
        ));
    }

    attrs.retain(|a| !a.path().is_ident("kwarg") && !a.path().is_ident("rest"));

    Ok(ParamAttrs {
        kwarg_only,
        kwarg_alias,
        is_rest,
    })
}

fn last_ident_name(ty: &Type) -> Option<String> {
    if let Type::Path(type_path) = ty {
        type_path
            .path
            .segments
            .last()
            .map(|seg| seg.ident.to_string())
    } else {
        None
    }
}

fn is_runtime_type(ty: &Type) -> bool {
    if let Type::Reference(TypeReference {
        mutability: Some(_),
        elem,
        ..
    }) = ty
    {
        return last_ident_name(elem).as_deref() == Some("Runtime");
    }
    false
}

fn is_command_ref_type(ty: &Type) -> bool {
    if let Type::Reference(TypeReference {
        mutability: None,
        elem,
        ..
    }) = ty
    {
        return last_ident_name(elem).as_deref() == Some("Command");
    }
    false
}

fn is_str_ref_type(ty: &Type) -> bool {
    if let Type::Reference(TypeReference {
        mutability: None,
        elem,
        ..
    }) = ty
    {
        return last_ident_name(elem).as_deref() == Some("str");
    }
    false
}

fn is_value_slice_ref(ty: &Type) -> bool {
    if let Type::Reference(TypeReference {
        mutability: None,
        elem,
        ..
    }) = ty
        && let Type::Slice(TypeSlice { elem: inner, .. }) = &**elem
    {
        return last_ident_name(inner).as_deref() == Some("Value");
    }
    false
}

fn is_kwargs_map_ref(ty: &Type) -> bool {
    if let Type::Reference(TypeReference {
        mutability: None,
        elem,
        ..
    }) = ty
    {
        return last_ident_name(elem).as_deref() == Some("HashMap");
    }
    false
}

fn unwrap_option(ty: &Type) -> Option<&Type> {
    let Type::Path(type_path) = ty else {
        return None;
    };
    let seg = type_path.path.segments.last()?;
    if seg.ident != "Option" {
        return None;
    }
    let PathArguments::AngleBracketed(ref args) = seg.arguments else {
        return None;
    };
    match args.args.first()? {
        GenericArgument::Type(inner) => Some(inner),
        _ => None,
    }
}

fn unwrap_vec(ty: &Type) -> Option<&Type> {
    let Type::Path(type_path) = ty else {
        return None;
    };
    let seg = type_path.path.segments.last()?;
    if seg.ident != "Vec" {
        return None;
    }
    let PathArguments::AngleBracketed(ref args) = seg.arguments else {
        return None;
    };
    match args.args.first()? {
        GenericArgument::Type(inner) => Some(inner),
        _ => None,
    }
}

fn unwrap_hashmap_value(ty: &Type) -> Option<&Type> {
    let Type::Path(type_path) = ty else {
        return None;
    };
    let seg = type_path.path.segments.last()?;
    if seg.ident != "HashMap" {
        return None;
    }
    let PathArguments::AngleBracketed(ref args) = seg.arguments else {
        return None;
    };
    let mut iter = args.args.iter();
    let key_ty = match iter.next()? {
        GenericArgument::Type(t) => t,
        _ => return None,
    };
    if last_ident_name(key_ty).as_deref() != Some("String") {
        return None;
    }
    match iter.next()? {
        GenericArgument::Type(val_ty) => Some(val_ty),
        _ => None,
    }
}

fn is_supported_scalar(ty: &Type) -> bool {
    matches!(
        last_ident_name(ty).as_deref(),
        Some("String" | "i32" | "i64" | "usize" | "f32" | "f64" | "bool" | "Value")
    )
}

fn is_composite_value(ty: &Type) -> bool {
    last_ident_name(ty).as_deref() == Some("CompositeValue")
}

/// Classification for a single parameter in a normal `#[command]` method.
enum ParamBinding {
    Runtime,
    CommandRef,
    RestSlice {
        start_idx: usize,
    },
    Extracted {
        extraction: proc_macro2::TokenStream,
        var_ident: syn::Ident,
        consumes_positional: bool,
        is_rest: bool,
    },
}

fn build_param_binding(
    pat: &Pat,
    ty: &Type,
    pos_idx: usize,
    param_attrs: &ParamAttrs,
    allow_int_to_float: bool,
    koi: &proc_macro2::TokenStream,
) -> syn::Result<ParamBinding> {
    if is_runtime_type(ty) {
        return Ok(ParamBinding::Runtime);
    }
    if is_command_ref_type(ty) {
        return Ok(ParamBinding::CommandRef);
    }

    let var_ident = match pat {
        Pat::Ident(pat_ident) => pat_ident.ident.clone(),
        _ => {
            return Err(syn::Error::new_spanned(
                pat,
                "only simple identifiers are supported as #[command] parameter names",
            ));
        }
    };

    let param_name = param_attrs
        .kwarg_alias
        .clone()
        .unwrap_or_else(|| var_ident.to_string());

    // Handle `#[rest]` variadic positional parameter.
    if param_attrs.is_rest {
        if is_value_slice_ref(ty) {
            return Ok(ParamBinding::RestSlice { start_idx: pos_idx });
        }
        if let Some(elem_ty) = unwrap_vec(ty)
            && is_supported_scalar(elem_ty)
        {
            let extraction = quote! {
                let #var_ident: Vec<#elem_ty> = match #koi::__private::extract_rest::<#elem_ty>(
                    args,
                    #pos_idx,
                    #param_name,
                    #allow_int_to_float,
                ) {
                    Ok(v) => v,
                    Err(e) => return #koi::DispatchResult::Error(e),
                };
            };
            return Ok(ParamBinding::Extracted {
                extraction,
                var_ident,
                consumes_positional: false,
                is_rest: true,
            });
        }
        return Err(syn::Error::new_spanned(
            ty,
            "#[rest] requires `&[Value]` or `Vec<T>` where T is a supported scalar/Value type",
        ));
    }

    let kwarg_only = param_attrs.kwarg_only;

    // Handle `Option<Inner>`.
    if let Some(inner) = unwrap_option(ty) {
        if is_str_ref_type(inner) {
            let extraction = quote! {
                let #var_ident: Option<&str> = match #koi::__private::extract_opt_str(
                    args,
                    kwargs,
                    #pos_idx,
                    #param_name,
                    #kwarg_only,
                ) {
                    Ok(v) => v,
                    Err(e) => return #koi::DispatchResult::Error(e),
                };
            };
            return Ok(ParamBinding::Extracted {
                extraction,
                var_ident,
                consumes_positional: !kwarg_only,
                is_rest: false,
            });
        }
        if let Some(elem_ty) = unwrap_vec(inner)
            && is_supported_scalar(elem_ty)
        {
            let extraction = quote! {
                let #var_ident: Option<Vec<#elem_ty>> = match #koi::__private::extract_opt_list::<#elem_ty>(
                    kwargs,
                    #param_name,
                    #allow_int_to_float,
                ) {
                    Ok(v) => v,
                    Err(e) => return #koi::DispatchResult::Error(e),
                };
            };
            return Ok(ParamBinding::Extracted {
                extraction,
                var_ident,
                consumes_positional: false,
                is_rest: false,
            });
        }
        if let Some(val_ty) = unwrap_hashmap_value(inner)
            && is_supported_scalar(val_ty)
        {
            let extraction = quote! {
                let #var_ident: Option<::std::collections::HashMap<String, #val_ty>> =
                    match #koi::__private::extract_opt_dict::<#val_ty>(
                        kwargs,
                        #param_name,
                        #allow_int_to_float,
                    ) {
                        Ok(v) => v,
                        Err(e) => return #koi::DispatchResult::Error(e),
                    };
            };
            return Ok(ParamBinding::Extracted {
                extraction,
                var_ident,
                consumes_positional: false,
                is_rest: false,
            });
        }
        if is_composite_value(inner) {
            let extraction = quote! {
                let #var_ident: Option<#koi::CompositeValue> =
                    match #koi::__private::extract_opt_composite(kwargs, #param_name) {
                        Ok(v) => v,
                        Err(e) => return #koi::DispatchResult::Error(e),
                    };
            };
            return Ok(ParamBinding::Extracted {
                extraction,
                var_ident,
                consumes_positional: false,
                is_rest: false,
            });
        }
        if is_supported_scalar(inner) {
            let extraction = quote! {
                let #var_ident: Option<#inner> = match #koi::__private::extract_opt_scalar::<#inner>(
                    args,
                    kwargs,
                    #pos_idx,
                    #param_name,
                    #kwarg_only,
                    #allow_int_to_float,
                ) {
                    Ok(v) => v,
                    Err(e) => return #koi::DispatchResult::Error(e),
                };
            };
            return Ok(ParamBinding::Extracted {
                extraction,
                var_ident,
                consumes_positional: !kwarg_only,
                is_rest: false,
            });
        }
        return Err(syn::Error::new_spanned(
            ty,
            format!(
                "unsupported Option inner type for parameter '{}'",
                var_ident
            ),
        ));
    }

    // Required types
    if is_str_ref_type(ty) {
        let extraction = quote! {
            let #var_ident: &str = match #koi::__private::extract_str(
                args,
                kwargs,
                #pos_idx,
                #param_name,
                #kwarg_only,
            ) {
                Ok(v) => v,
                Err(e) => return #koi::DispatchResult::Error(e),
            };
        };
        return Ok(ParamBinding::Extracted {
            extraction,
            var_ident,
            consumes_positional: !kwarg_only,
            is_rest: false,
        });
    }

    if let Some(elem_ty) = unwrap_vec(ty)
        && is_supported_scalar(elem_ty)
    {
        let extraction = quote! {
            let #var_ident: Vec<#elem_ty> = match #koi::__private::extract_list::<#elem_ty>(
                kwargs,
                #param_name,
                #allow_int_to_float,
            ) {
                Ok(v) => v,
                Err(e) => return #koi::DispatchResult::Error(e),
            };
        };
        return Ok(ParamBinding::Extracted {
            extraction,
            var_ident,
            consumes_positional: false,
            is_rest: false,
        });
    }

    if let Some(val_ty) = unwrap_hashmap_value(ty)
        && is_supported_scalar(val_ty)
    {
        let extraction = quote! {
            let #var_ident: ::std::collections::HashMap<String, #val_ty> =
                match #koi::__private::extract_dict::<#val_ty>(
                    kwargs,
                    #param_name,
                    #allow_int_to_float,
                ) {
                    Ok(v) => v,
                    Err(e) => return #koi::DispatchResult::Error(e),
                };
        };
        return Ok(ParamBinding::Extracted {
            extraction,
            var_ident,
            consumes_positional: false,
            is_rest: false,
        });
    }

    if is_composite_value(ty) {
        let extraction = quote! {
            let #var_ident: #koi::CompositeValue =
                match #koi::__private::extract_composite(kwargs, #param_name) {
                    Ok(v) => v,
                    Err(e) => return #koi::DispatchResult::Error(e),
                };
        };
        return Ok(ParamBinding::Extracted {
            extraction,
            var_ident,
            consumes_positional: false,
            is_rest: false,
        });
    }

    if is_supported_scalar(ty) {
        let extraction = quote! {
            let #var_ident: #ty = match #koi::__private::extract_scalar::<#ty>(
                args,
                kwargs,
                #pos_idx,
                #param_name,
                #kwarg_only,
                #allow_int_to_float,
            ) {
                Ok(v) => v,
                Err(e) => return #koi::DispatchResult::Error(e),
            };
        };
        return Ok(ParamBinding::Extracted {
            extraction,
            var_ident,
            consumes_positional: !kwarg_only,
            is_rest: false,
        });
    }

    Err(syn::Error::new_spanned(
        ty,
        format!("unsupported parameter type for '{}'", var_ident),
    ))
}

/// Return-type classification for a `#[command]` method.
enum HandlerReturnKind {
    Unit,
    DispatchResult,
    Result,
}

fn classify_return_type(output: &syn::ReturnType) -> syn::Result<HandlerReturnKind> {
    match output {
        syn::ReturnType::Default => Ok(HandlerReturnKind::Unit),
        syn::ReturnType::Type(_, ty) => match &**ty {
            Type::Tuple(tuple) if tuple.elems.is_empty() => Ok(HandlerReturnKind::Unit),
            Type::Path(type_path) => {
                let last = type_path
                    .path
                    .segments
                    .last()
                    .map(|s| s.ident.to_string())
                    .unwrap_or_default();
                match last.as_str() {
                    "DispatchResult" => Ok(HandlerReturnKind::DispatchResult),
                    "Result" => Ok(HandlerReturnKind::Result),
                    other => Err(syn::Error::new_spanned(
                        ty,
                        format!(
                            "unsupported #[command] return type '{}'; expected (), DispatchResult, or Result<()>",
                            other
                        ),
                    )),
                }
            }
            _ => Err(syn::Error::new_spanned(
                ty,
                "unsupported #[command] return type; expected (), DispatchResult, or Result<()>",
            )),
        },
    }
}

fn emit_call_expr(
    method_ident: &syn::Ident,
    arg_expressions: &[proc_macro2::TokenStream],
    return_kind: HandlerReturnKind,
    is_async_fn: bool,
    koi: &proc_macro2::TokenStream,
) -> proc_macro2::TokenStream {
    let await_suffix = if is_async_fn {
        quote!(.await)
    } else {
        quote!()
    };
    match return_kind {
        HandlerReturnKind::Unit => quote! {
            self.#method_ident(#(#arg_expressions),*)#await_suffix;
            #koi::DispatchResult::Continue
        },
        HandlerReturnKind::DispatchResult => quote! {
            self.#method_ident(#(#arg_expressions),*)#await_suffix
        },
        HandlerReturnKind::Result => quote! {
            match self.#method_ident(#(#arg_expressions),*)#await_suffix {
                Ok(()) => #koi::DispatchResult::Continue,
                Err(e) => #koi::DispatchResult::Error(e.into()),
            }
        },
    }
}

fn emit_command_binding(koi: &proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    quote! {
        let __koi_cmd_owned: #koi::Command = match runtime.current_command() {
            Some(c) => c.clone(),
            None => {
                let mut __params: Vec<#koi::Parameter> = args.iter().cloned().map(#koi::Parameter::from).collect();
                for (__k, __v) in kwargs {
                    __params.push(#koi::Parameter::Composite(__k.clone(), __v.clone()));
                }
                #koi::Command::new(name, __params)
            }
        };
        let __koi_cmd_ref: &#koi::Command = &__koi_cmd_owned;
    }
}

/// Attribute macro for marking a method inside a `#[command_handler]` impl block as a KoiLang command.
///
/// Supported options:
/// - `#[command]` - uses the method name as the command name
/// - `#[command(name = "custom_name")]` - uses the specified command name
/// - `#[command(allow_int_to_float)]` - allows integers for float parameters
/// - `#[command(fallback)]` - catches all unhandled commands in the impl block
#[proc_macro_attribute]
pub fn command(attr: TokenStream, item: TokenStream) -> TokenStream {
    let _attr = proc_macro2::TokenStream::from(attr);
    let input_fn = parse_macro_input!(item as ItemFn);
    let expanded = quote! {
        #input_fn
    };
    TokenStream::from(expanded)
}

/// Attribute macro for generating a `CommandHandler` or `AsyncCommandHandler` implementation
/// from an `impl` block.
///
/// - If all `#[command]` methods are synchronous `fn` (and no `async` attribute is passed),
///   generates `impl CommandHandler for T`.
/// - If any `#[command]` method is `async fn`, or `#[command_handler(async)]` is specified,
///   generates `impl AsyncCommandHandler for T` (mixing `fn` and `async fn` commands freely).
#[proc_macro_attribute]
pub fn command_handler(attr: TokenStream, item: TokenStream) -> TokenStream {
    let mut force_async = false;
    if !attr.is_empty() {
        let attr_ts = proc_macro2::TokenStream::from(attr);
        let parsed = syn::parse2::<syn::Token![async]>(attr_ts);
        match parsed {
            Ok(_) => force_async = true,
            Err(_) => {
                return syn::Error::new(
                    Span::call_site(),
                    "unsupported #[command_handler] argument; expected `#[command_handler]` or `#[command_handler(async)]`",
                )
                .to_compile_error()
                .into();
            }
        }
    }

    let mut input_impl = parse_macro_input!(item as ItemImpl);
    let self_ty = input_impl.self_ty.clone();
    let koi = koilang_crate();

    let mut has_async_cmd = force_async;
    for item in &input_impl.items {
        if let ImplItem::Fn(method) = item
            && has_command_attr(&method.attrs)
            && method.sig.asyncness.is_some()
        {
            has_async_cmd = true;
        }
    }

    let mut match_arms = Vec::new();
    let mut handled_names: Vec<String> = Vec::new();
    let mut fallback_arm: Option<proc_macro2::TokenStream> = None;

    for item in &mut input_impl.items {
        let ImplItem::Fn(method) = item else {
            continue;
        };
        if !has_command_attr(&method.attrs) {
            continue;
        }

        let method_name = method.sig.ident.to_string();
        let is_async_fn = method.sig.asyncness.is_some();
        let options = match parse_command_options(&method.attrs, &method_name) {
            Ok(opts) => opts,
            Err(e) => return e.to_compile_error().into(),
        };

        let method_ident = method.sig.ident.clone();
        let return_kind = match classify_return_type(&method.sig.output) {
            Ok(kind) => kind,
            Err(e) => return e.to_compile_error().into(),
        };

        if options.fallback {
            if fallback_arm.is_some() {
                return syn::Error::new_spanned(
                    &method.sig.ident,
                    "only one #[command(fallback)] method is allowed per impl block",
                )
                .to_compile_error()
                .into();
            }

            let mut needs_cmd = false;
            let mut arg_expressions = Vec::new();
            for param in method.sig.inputs.iter_mut().skip(1) {
                let syn::FnArg::Typed(PatType { attrs, ty, .. }) = param else {
                    continue;
                };
                if let Err(e) = parse_and_strip_param_attrs(attrs) {
                    return e.to_compile_error().into();
                }
                if is_runtime_type(ty) {
                    arg_expressions.push(quote!(runtime));
                } else if is_command_ref_type(ty) {
                    needs_cmd = true;
                    arg_expressions.push(quote!(__koi_cmd_ref));
                } else if is_str_ref_type(ty) {
                    arg_expressions.push(quote!(name));
                } else if last_ident_name(ty).as_deref() == Some("String") {
                    arg_expressions.push(quote!(name.to_string()));
                } else if is_value_slice_ref(ty) {
                    arg_expressions.push(quote!(args));
                } else if is_kwargs_map_ref(ty) {
                    arg_expressions.push(quote!(kwargs));
                } else {
                    return syn::Error::new_spanned(
                        ty,
                        "unsupported #[command(fallback)] parameter type; expected &str, String, &[Value], &HashMap<String, CompositeValue>, &Command, or &mut Runtime",
                    )
                    .to_compile_error()
                    .into();
                }
            }

            let cmd_setup = if needs_cmd {
                emit_command_binding(&koi)
            } else {
                quote!()
            };
            let call_expr = emit_call_expr(
                &method_ident,
                &arg_expressions,
                return_kind,
                is_async_fn,
                &koi,
            );
            fallback_arm = Some(quote! {
                _ => {
                    #cmd_setup
                    #call_expr
                }
            });
            continue;
        }

        let cmd_name_lit = options.name;
        handled_names.push(cmd_name_lit.clone());
        let mut arg_extractions = Vec::new();
        let mut arg_expressions = Vec::new();
        let mut pos_idx: usize = 0;
        let mut has_rest = false;
        let mut needs_cmd = false;

        for param in method.sig.inputs.iter_mut().skip(1) {
            let syn::FnArg::Typed(PatType { attrs, pat, ty, .. }) = param else {
                continue;
            };
            let param_attrs = match parse_and_strip_param_attrs(attrs) {
                Ok(pa) => pa,
                Err(e) => return e.to_compile_error().into(),
            };
            let binding = match build_param_binding(
                pat,
                ty,
                pos_idx,
                &param_attrs,
                options.allow_int_to_float,
                &koi,
            ) {
                Ok(b) => b,
                Err(e) => return e.to_compile_error().into(),
            };
            match binding {
                ParamBinding::Runtime => {
                    arg_expressions.push(quote!(runtime));
                }
                ParamBinding::CommandRef => {
                    needs_cmd = true;
                    arg_expressions.push(quote!(__koi_cmd_ref));
                }
                ParamBinding::RestSlice { start_idx } => {
                    has_rest = true;
                    arg_expressions.push(quote!(args.get(#start_idx..).unwrap_or(&[])));
                }
                ParamBinding::Extracted {
                    extraction,
                    var_ident,
                    consumes_positional,
                    is_rest,
                } => {
                    arg_extractions.push(extraction);
                    arg_expressions.push(quote!(#var_ident));
                    if consumes_positional {
                        pos_idx += 1;
                    }
                    if is_rest {
                        has_rest = true;
                    }
                }
            }
        }

        let positional_check = if !has_rest && !needs_cmd {
            quote! {
                if let Err(e) = #koi::__private::check_max_positional(#cmd_name_lit, args, #pos_idx) {
                    return #koi::DispatchResult::Error(e);
                }
            }
        } else {
            quote!()
        };

        let cmd_setup = if needs_cmd {
            emit_command_binding(&koi)
        } else {
            quote!()
        };

        let call_expr = emit_call_expr(
            &method_ident,
            &arg_expressions,
            return_kind,
            is_async_fn,
            &koi,
        );

        match_arms.push(quote! {
            #cmd_name_lit => {
                #positional_check
                #cmd_setup
                #(#arg_extractions)*
                #call_expr
            }
        });
    }

    let has_fallback = fallback_arm.is_some();
    let default_arm = fallback_arm.unwrap_or_else(|| {
        quote! {
            _ => #koi::DispatchResult::Error(#koi::KoiError::command_not_found(name)),
        }
    });

    let trait_impl = if has_async_cmd {
        let can_handle_method = if has_fallback {
            quote!()
        } else if handled_names.is_empty() {
            quote! {
                fn can_handle(&self, _name: &str) -> bool {
                    false
                }
            }
        } else {
            quote! {
                fn can_handle(&self, name: &str) -> bool {
                    matches!(name, #(#handled_names)|*)
                }
            }
        };

        quote! {
            impl #koi::AsyncCommandHandler for #self_ty {
                fn handle_command_async<'a>(
                    &'a mut self,
                    name: &'a str,
                    args: &'a [#koi::Value],
                    kwargs: &'a ::std::collections::HashMap<String, #koi::CompositeValue>,
                    runtime: &'a mut #koi::Runtime,
                ) -> #koi::BoxFuture<'a, #koi::DispatchResult> {
                    ::std::boxed::Box::pin(async move {
                        match name {
                            #(#match_arms)*
                            #default_arm
                        }
                    })
                }

                #can_handle_method
            }
        }
    } else {
        quote! {
            impl #koi::CommandHandler for #self_ty {
                fn handle_command(
                    &mut self,
                    name: &str,
                    args: &[#koi::Value],
                    kwargs: &::std::collections::HashMap<String, #koi::CompositeValue>,
                    runtime: &mut #koi::Runtime,
                ) -> #koi::DispatchResult {
                    match name {
                        #(#match_arms)*
                        #default_arm
                    }
                }
            }
        }
    };

    let expanded = quote! {
        #input_impl

        #trait_impl
    };

    TokenStream::from(expanded)
}
