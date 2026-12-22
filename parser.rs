use proc_macro::{Delimiter, Group, TokenStream, TokenTree};
use std::collections::BTreeMap;
pub type Tokens = Vec<TokenTree>;
pub type ParseResult<T> = Result<T, String>;
pub fn tokens(stream: TokenStream) -> Tokens {
    stream.into_iter().collect()
}
pub fn stream(t: &[TokenTree]) -> TokenStream {
    t.iter().cloned().collect()
}
pub fn code(t: &[TokenTree]) -> String {
    stream(t).to_string()
}
pub fn ident(t: &TokenTree, name: &str) -> bool {
    matches!(t, TokenTree::Ident(i) if i.to_string()==name)
}
pub fn punct(t: &TokenTree, c: char) -> bool {
    matches!(t, TokenTree::Punct(p) if p.as_char()==c)
}
pub fn group(t: &TokenTree, delim: Delimiter) -> Option<&Group> {
    match t {
        TokenTree::Group(g) if g.delimiter() == delim => Some(g),
        _ => None,
    }
}
pub fn split(t: &[TokenTree]) -> Vec<Tokens> {
    // Attribute expressions can contain comparisons, closures, turbofish and
    // nested generic arguments. Parse genuine Rust expression lists before
    // falling back to the existing type/DSL token grammar.
    use quote::ToTokens;
    use syn::parse::Parser;
    if let Ok(values) =
        syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated.parse(stream(t))
    {
        return values
            .into_iter()
            .map(|value| tokens(value.into_token_stream().into()))
            .collect();
    }
    let mut depth = 0usize;
    let mut part = vec![];
    let mut result = vec![];
    for (i, tok) in t.iter().enumerate() {
        if punct(tok, '<') {
            depth += 1;
        }
        if punct(tok, '>') && (i == 0 || !punct(&t[i - 1], '-')) {
            depth = depth.saturating_sub(1);
        }
        if punct(tok, ',') && depth == 0 {
            result.push(std::mem::take(&mut part));
        } else {
            part.push(tok.clone());
        }
    }
    if !part.is_empty() {
        result.push(part);
    }
    result
}
pub fn split_enhancers(t: &[TokenTree]) -> ParseResult<Vec<Tokens>> {
    use quote::{ToTokens, quote};
    use syn::parse::{ParseStream, Parser};
    let parse = |input: ParseStream<'_>| -> syn::Result<Vec<Tokens>> {
        let mut result = Vec::new();
        while !input.is_empty() {
            let prefix = input.fork();
            let mut entry = Vec::new();
            if prefix
                .parse::<syn::Ident>()
                .is_ok_and(|name| name == "external")
                && prefix.peek(syn::Token![=])
            {
                let name: syn::Ident = input.parse()?;
                let equals: syn::Token![=] = input.parse()?;
                entry.extend(tokens(quote!(#name #equals).into()));
            }
            let fork = input.fork();
            let di = fork
                .parse::<syn::Ident>()
                .ok()
                .filter(|name| matches!(name.to_string().as_str(), "Di" | "di"));
            if di.is_some() && fork.peek(syn::token::Paren) {
                let name: syn::Ident = input.parse()?;
                let inner;
                syn::parenthesized!(inner in input);
                let ty: syn::Type = inner.parse()?;
                if !inner.is_empty() {
                    return Err(inner.error("Di expects exactly one Rust type"));
                }
                entry.extend(tokens(quote!(#name(#ty)).into()));
            } else {
                let expression: syn::Expr = input.parse()?;
                // Bare class paths use the same DI registration as Di(T).
                // Calls, constants and local bindings remain value expressions.
                let class = matches!(&expression, syn::Expr::Path(path)
                    if path.qself.is_none() && path.path.segments.last().is_some_and(|segment| {
                        let name = segment.ident.to_string();
                        name.starts_with(char::is_uppercase) && name.chars().any(char::is_lowercase)
                    }));
                if class {
                    entry.extend(tokens(quote!(Di(#expression)).into()));
                } else {
                    entry.extend(tokens(expression.into_token_stream().into()));
                }
            }
            result.push(entry);
            if input.is_empty() {
                break;
            }
            input.parse::<syn::Token![,]>()?;
        }
        Ok(result)
    };
    parse
        .parse(stream(t))
        .map_err(|error| format!("invalid enhancer list: {error}"))
}
pub fn literal(t: &[TokenTree]) -> ParseResult<String> {
    match t {
        [TokenTree::Literal(l)]
            if l.to_string().starts_with('"')
                || l.to_string().starts_with("r\"")
                || l.to_string().starts_with("r#") =>
        {
            Ok(l.to_string())
        }
        _ => Err("expected a string literal".into()),
    }
}
pub fn options(
    args: TokenStream,
    positional: Option<&str>,
) -> ParseResult<BTreeMap<String, Tokens>> {
    let mut map = BTreeMap::new();
    let mut entries = tokens(args);
    if let [one] = entries.as_slice()
        && let Some(object) = group(one, Delimiter::Brace)
    {
        entries = tokens(object.stream());
    }
    for part in split(&entries) {
        let (key, val) = if part.len() >= 3 && (punct(&part[1], '=')
            || (punct(&part[1], ':') && !punct(&part[2], ':'))) {
            let TokenTree::Ident(k) = &part[0] else {
                return Err("expected option name".into());
            };
            (k.to_string(), part[2..].to_vec())
        } else if positional == Some("path") && matches!(part.as_slice(), [TokenTree::Ident(k)] if k.to_string().chars().any(char::is_uppercase)) {
            ("path".into(), part)
        } else if let [TokenTree::Ident(k)] = part.as_slice() {
            (k.to_string(), vec![])
        } else if let Some(k) = positional {
            (k.to_owned(), part)
        } else {
            return Err("expected name = value option".into());
        };
        if map.insert(key.clone(), val).is_some() {
            return Err(format!("duplicate option {key}"));
        }
    }
    Ok(map)
}
pub fn list(t: &[TokenTree]) -> ParseResult<Vec<Tokens>> {
    if let [one] = t
        && let Some(g) = group(one, Delimiter::Bracket)
    {
        return Ok(split(&tokens(g.stream())));
    }
    Err("expected a bracketed list".into())
}
#[derive(Clone)]
pub struct Attribute {
    pub name: String,
    pub args: Tokens,
    pub original: Tokens,
}
// Normalize recognized NestJS spellings only, preserving unrelated Rust attributes.
// Both public spellings feed the same validation and code generation paths.
fn decorator_name(name: &str) -> &str {
    match name {
        "Get" => "get",
        "Post" => "post",
        "Put" => "put",
        "Patch" => "patch",
        "Delete" => "delete",
        "Options" => "options",
        "Head" => "head",
        "All" => "all",
        "Search" => "search",
        "Propfind" => "propfind",
        "Proppatch" => "proppatch",
        "Mkcol" => "mkcol",
        "Copy" => "copy",
        "Move" => "move_route",
        "Lock" => "lock",
        "Unlock" => "unlock",
        "QueryMethod" => "query_route",
        "Sse" => "sse",
        "SseSignal" => "sse_signal",
        "RequestMapping" => "request_mapping",
        "HttpCode" => "http_code",
        "Header" => "header",
        "Version" => "version",
        "UseGuards" => "use_guards",
        "UsePipes" => "use_pipes",
        "UseInterceptors" => "use_interceptors",
        "UseFilters" => "use_filters",
        "SerializeOptions" | "SetMetadata" | "Roles" | "ReadPermission" | "WritePermission"
        | "ModifyPermission" | "DeletePermission" => "set_metadata",
        "Redirect" => "redirect",
        "Render" => "render",
        "Inject" | "InjectRepository" => "inject",
        "Instantiate" => "instantiate",
        "Optional" => "optional",
        "Global" => "global",
        "Module" => "module",
        "InjectProperty" => "inject_property",
        "OnModuleInit" => "on_module_init",
        "OnModuleDestroy" => "on_module_destroy",
        "OnApplicationBootstrap" => "on_application_bootstrap",
        "BeforeApplicationShutdown" => "before_application_shutdown",
        "OnApplicationShutdown" => "on_application_shutdown",
        "Param" => "param",
        "Query" => "query",
        "Body" => "body",
        "Headers" => "headers",
        "Req" | "Request" => "req",
        "Res" | "Response" => "res",
        "Next" => "next",
        "Ip" => "ip",
        "RawBody" => "raw_body",
        "Cookies" => "cookies",
        "SignedCookies" => "signed_cookies",
        "Session" => "session",
        "UploadedFile" => "file",
        "UploadedFiles" => "files",
        "HostParam" => "host",
        "Custom" => "custom",
        _ => name,
    }
}
pub(crate) fn attribute_name(path: &syn::Path) -> String {
    use quote::ToTokens;
    if let Some(name) = path.get_ident() {
        return decorator_name(&name.to_string()).to_owned();
    }
    let segments = path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect::<Vec<_>>();
    if segments.len() == 2 && matches!(segments[0].as_str(), "nest_macros" | "nest_core" | "nest") {
        return decorator_name(&segments[1]).to_owned();
    }
    path.to_token_stream().to_string()
}
pub fn attributes(t: &[TokenTree]) -> ParseResult<(Vec<Attribute>, usize)> {
    let mut attrs = vec![];
    let mut i = 0;
    while i + 1 < t.len() && punct(&t[i], '#') {
        let Some(g) = group(&t[i + 1], Delimiter::Bracket) else {
            break;
        };
        let meta: syn::Meta =
            syn::parse(g.stream()).map_err(|error| format!("invalid attribute: {error}"))?;
        let name = attribute_name(meta.path());
        // Ordinary Rust attributes may use name-value or qualified paths.
        // Nest's recognized method/field attributes require a bare name or
        // parenthesized arguments; never silently discard malformed arguments.
        let nest = matches!(
            name.as_str(),
            "get"
                | "post"
                | "put"
                | "patch"
                | "delete"
                | "options"
                | "head"
                | "all"
                | "search"
                | "propfind"
                | "proppatch"
                | "mkcol"
                | "copy"
                | "move_route"
                | "lock"
                | "unlock"
                | "query_route"
                | "sse"
                | "request_mapping"
                | "sse_signal"
                | "http_code"
                | "header"
                | "version"
                | "use_guards"
                | "use_pipes"
                | "use_interceptors"
                | "use_filters"
                | "set_metadata"
                | "redirect"
                | "render"
                | "inject"
                | "instantiate"
                | "optional"
                | "global"
                | "module"
                | "inject_property"
                | "on_module_init"
                | "on_module_destroy"
                | "on_application_bootstrap"
                | "before_application_shutdown"
                | "on_application_shutdown"
                | "param"
                | "query"
                | "body"
                | "headers"
                | "req"
                | "res"
                | "next"
                | "ip"
                | "raw_body"
                | "cookies"
                | "signed_cookies"
                | "session"
                | "file"
                | "files"
                | "host"
                | "custom"
        );
        let serializer = name == "set_metadata" && meta.path().segments.last()
            .is_some_and(|segment| segment.ident == "SerializeOptions");
        let custom_metadata = meta.path().get_ident().filter(|id|
            matches!(id.to_string().as_str(), "Roles" | "ReadPermission" | "WritePermission"
                | "ModifyPermission" | "DeletePermission")).cloned();
        let repository = name == "inject" && meta.path().segments.last()
            .is_some_and(|segment| segment.ident == "InjectRepository");
        let mut args = match meta {
            syn::Meta::Path(_) => vec![],
            syn::Meta::List(list) if matches!(list.delimiter, syn::MacroDelimiter::Paren(_)) => {
                tokens(list.tokens.into())
            }
            _ if nest => {
                return Err(format!(
                    "invalid Nest attribute #{name}: expected parenthesized arguments"
                ));
            }
            _ => vec![],
        };
        if serializer {
            args = serialize_options(&args)?;
        }
        if let Some(function) = custom_metadata {
            // These are application functions returning NativeMetadataEntry.
            // Missing permissions must be a compile error, never a no-op.
            args = tokens(format!("{function}({})", code(&args))
                .parse::<TokenStream>().map_err(|e| e.to_string())?);
        }
        if repository {
            let parts = split(&args);
            let [entity, rest @ ..] = parts.as_slice() else {
                return Err("InjectRepository requires an entity type".into());
            };
            syn::parse::<syn::Type>(stream(entity)).map_err(|e| e.to_string())?;
            let source = match rest {
                [] => "None".to_owned(),
                [name] => format!("Some({})", code(name)),
                _ => return Err("InjectRepository expects an entity and optional connection name".into()),
            };
            args = tokens(format!("token = ::nest_sea::getRepositoryToken::<{}>({source})", code(entity))
                .parse::<TokenStream>().map_err(|e| e.to_string())?);
        }
        attrs.push(Attribute {
            name,
            args,
            original: t[i..i + 2].to_vec(),
        });
        i += 2;
    }
    Ok((attrs, i))
}
pub fn attr_one<'a>(attrs: &'a [Attribute], name: &str) -> ParseResult<Option<&'a Attribute>> {
    let mut matches = attrs.iter().filter(|a| a.name == name);
    let first = matches.next();
    if matches.next().is_some() {
        Err(format!("duplicate #[{name}]"))
    } else {
        Ok(first)
    }
}
pub fn wrapped_type(t: &[TokenTree], name: &str) -> Option<Tokens> {
    use quote::ToTokens;
    let ty: syn::Type = syn::parse(stream(t)).ok()?;
    let syn::Type::Path(path) = ty else {
        return None;
    };
    if path.qself.is_some() {
        return None;
    }
    let last = path.path.segments.last()?;
    if last.ident != name {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return None;
    };
    if args.args.len() != 1 {
        return None;
    }
    let syn::GenericArgument::Type(inner) = args.args.first()? else {
        return None;
    };
    Some(tokens(inner.to_token_stream().into()))
}
pub struct Param {
    pub attrs: Vec<Attribute>,
    pub ty: Tokens,
}
pub struct Method {
    pub name: String,
    pub call_name: String,
    pub attrs: Vec<Attribute>,
    pub args: Vec<Param>,
    pub receiver: bool,
    pub asynchronous: bool,
    pub inferred_lifecycle: bool,
    #[cfg(feature = "swagger-response-metadata")]
    pub return_type: Option<Tokens>,
}
pub const ROUTE_ATTRS: &[&str] = &[
    "get",
    "post",
    "put",
    "patch",
    "delete",
    "options",
    "head",
    "all",
    "search",
    "http_code",
    "header",
    "version",
    "use_guards",
    "use_pipes",
    "use_interceptors",
    "use_filters",
    "set_metadata",
    "inject_property",
    "on_module_init",
    "on_module_destroy",
    "on_application_bootstrap",
    "before_application_shutdown",
    "on_application_shutdown",
    "propfind",
    "proppatch",
    "mkcol",
    "copy",
    "move_route",
    "lock",
    "unlock",
    "query_route",
    "redirect",
    "render",
    "sse",
    "request_mapping",
    "inject",
    "instantiate",
];
pub const PARAM_ATTRS: &[&str] = &[
    "inject",
    "optional",
    "param",
    "query",
    "body",
    "headers",
    "req",
    "res",
    "next",
    "sse_signal",
    "ip",
    "raw_body",
    "cookies",
    "signed_cookies",
    "session",
    "file",
    "files",
    "host",
    "use_pipes",
    "custom",
];
/// Parse Rust headers with syn instead of treating every angle bracket or
/// trait path as an unsupported decorator. Body processing stays in the
/// existing nested-attribute compiler so existing decorator grammar is shared.
#[derive(Clone)]
pub struct RegistrationType {
    pub ty: String,
    pub trait_path: Option<String>,
    self_ty: syn::Type,
    generics: syn::Generics,
}
impl RegistrationType {
    fn from_impl(item: &syn::ItemImpl) -> ParseResult<Self> {
        use quote::ToTokens;
        if item.unsafety.is_some()
            || item.defaultness.is_some()
            || item
                .trait_
                .as_ref()
                .is_some_and(|(negative, _, _)| negative.is_some())
        {
            return Err("unsafe, negative or specialized provider impls are not supported".into());
        }
        Ok(Self {
            ty: item.self_ty.to_token_stream().to_string(),
            trait_path: item
                .trait_
                .as_ref()
                .map(|(_, path, _)| path.to_token_stream().to_string()),
            self_ty: (*item.self_ty).clone(),
            generics: item.generics.clone(),
        })
    }
    pub fn from_struct(input: TokenStream) -> ParseResult<Self> {
        use quote::{ToTokens, quote};
        let item: syn::ItemStruct = syn::parse(input).map_err(|e| e.to_string())?;
        let name = &item.ident;
        let (_, type_generics, _) = item.generics.split_for_impl();
        let self_ty: syn::Type =
            syn::parse2(quote!(#name #type_generics)).map_err(|e| e.to_string())?;
        Ok(Self {
            ty: self_ty.to_token_stream().to_string(),
            trait_path: None,
            self_ty,
            generics: item.generics,
        })
    }
    /// Preserve the user's bounds and add only registration's Send/Sync/static
    /// requirement. Dependencies/DTOs must satisfy their own bounds; Rust gives
    /// a normal compiler diagnostic if a generic implementation omits them.
    pub fn impl_parts(&self, require_default: bool) -> (String, String) {
        self.impl_parts_with_defaults(require_default, &[])
    }
    pub fn impl_parts_with_defaults(
        &self,
        require_default: bool,
        field_defaults: &[syn::Type],
    ) -> (String, String) {
        use quote::ToTokens;
        let mut generics = self.generics.clone();
        let ty = &self.self_ty;
        generics
            .make_where_clause()
            .predicates
            .push(syn::parse_quote!(#ty: ::std::marker::Send + ::std::marker::Sync + 'static));
        if require_default {
            generics
                .make_where_clause()
                .predicates
                .push(syn::parse_quote!(#ty: ::std::default::Default));
        }
        for field in field_defaults {
            generics
                .make_where_clause()
                .predicates
                .push(syn::parse_quote!(#field: ::std::default::Default));
        }
        let (impl_generics, _, where_clause) = generics.split_for_impl();
        (
            impl_generics.to_token_stream().to_string(),
            where_clause.to_token_stream().to_string(),
        )
    }
    pub fn static_call(&self, method: &str, args: &str) -> String {
        match &self.trait_path {
            Some(path) => format!("<{} as {path}>::{method}({args})", self.ty),
            None => format!("<{}>::{method}({args})", self.ty),
        }
    }
    pub fn receiver_call(&self, method: &str, receiver: &str, args: &str) -> String {
        let comma = if args.is_empty() { "" } else { "," };
        self.static_call(method, &format!("{receiver}{comma}{args}"))
    }
}
pub type ParsedImpl = (RegistrationType, TokenStream, Vec<Method>, Vec<String>, Option<usize>);
/// Parse complete Rust impl syntax, including braced const generic arguments,
/// associated macros/types and arbitrary ordinary parameter patterns. Only
/// nested Nest attributes are removed. Preserve bodies and ordinary attributes.
pub fn parse_impl(input: TokenStream, infer_lifecycle: bool, infer_constructor: bool) -> ParseResult<ParsedImpl> {
    use quote::ToTokens;
    use syn::{FnArg, ImplItem, Visibility};
    fn read_attrs(attrs: &[syn::Attribute]) -> ParseResult<Vec<Attribute>> {
        let ts: TokenStream = attrs
            .iter()
            .flat_map(|attr| TokenStream::from(attr.to_token_stream()))
            .collect();
        attributes(&tokens(ts)).map(|(attrs, _)| attrs)
    }
    fn remove_attrs(attrs: &mut Vec<syn::Attribute>, remove: &[&str]) {
        attrs.retain(|attr| !remove.contains(&attribute_name(attr.path()).as_str()));
    }
    let mut item: syn::ItemImpl =
        syn::parse(input).map_err(|e| format!("expected provider impl: {e}"))?;
    let ty = RegistrationType::from_impl(&item)?;
    let infer_constructor = infer_constructor && item.trait_.is_none()
        && !item.items.iter().any(|member| matches!(member, ImplItem::Fn(method)
            if method.attrs.iter().any(|a| attribute_name(a.path()) == "inject")));
    let mut missing_parameter = None;
    let mut methods = Vec::new();
    let mut public_methods = Vec::new();
    for member in &mut item.items {
        let ImplItem::Fn(method) = member else {
            let attrs = match member {
                ImplItem::Const(value) => &value.attrs,
                ImplItem::Type(value) => &value.attrs,
                ImplItem::Macro(value) => &value.attrs,
                _ => continue,
            };
            if read_attrs(attrs)?.iter().any(|a| {
                ROUTE_ATTRS.contains(&a.name.as_str()) || PARAM_ATTRS.contains(&a.name.as_str())
            }) {
                return Err("Nest method decorators require a method".into());
            }
            continue;
        };
        let name = method.sig.ident.to_string();
        let mut attrs = read_attrs(&method.attrs)?;
        // Inspect new before discarding undecorated methods. Keep explicit
        // constructors, inherited constructors and conditional helpers intact.
        let sig = &method.sig;
        if infer_constructor && name == "new" && sig.receiver().is_none()
            && sig.unsafety.is_none() && sig.abi.is_none() && sig.variadic.is_none()
            && sig.generics.params.is_empty() && !sig.inputs.is_empty()
            && !attrs.iter().any(|a| matches!(a.name.as_str(), "cfg" | "cfg_attr")
                || (ROUTE_ATTRS.contains(&a.name.as_str()) && a.name != "set_metadata"))
            && matches!(&sig.output, syn::ReturnType::Type(_, out)
                if matches!(&**out, syn::Type::Path(p) if p.path.is_ident("Self"))
                || out.to_token_stream().to_string() == item.self_ty.to_token_stream().to_string())
        {
            let mut injectable = true;
            let mut first_required = None;
            for (index, arg) in sig.inputs.iter().enumerate() {
                let FnArg::Typed(param) = arg else { continue };
                let parameter_type = tokens(param.ty.to_token_stream().into());
                let inner = wrapped_type(&parameter_type, "Option");
                if inner.is_none() && !param.attrs.iter().any(|a| attribute_name(a.path()) == "optional") {
                    first_required.get_or_insert(index);
                }
                let dep = inner.as_deref().unwrap_or(&parameter_type);
                injectable &= wrapped_type(dep, "Arc").is_some() || wrapped_type(dep, "ForwardRef").is_some();
            }
            if injectable {
                attrs.push(Attribute { name: "inject".into(), args: vec![], original: vec![] });
            } else {
                missing_parameter = first_required;
            }
        }
        let inferred = if infer_lifecycle
            && !attrs.iter().any(|a| {
                a.name == "cfg"
                    || a.name == "cfg_attr"
                    || (ROUTE_ATTRS.contains(&a.name.as_str()) && a.name != "set_metadata")
            }) {
            match name.as_str() {
                "onModuleInit" => Some("on_module_init"),
                "onModuleDestroy" => Some("on_module_destroy"),
                "onApplicationBootstrap" => Some("on_application_bootstrap"),
                "beforeApplicationShutdown" => Some("before_application_shutdown"),
                "onApplicationShutdown" => Some("on_application_shutdown"),
                _ => None,
            }
        } else {
            None
        };
        if let Some(hook) = inferred {
            attrs.push(Attribute {
                name: hook.into(),
                args: vec![],
                original: vec![],
            });
        }
        let mut custom_parameter = false;
        for arg in &method.sig.inputs {
            if let FnArg::Typed(param) = arg {
                custom_parameter |= read_attrs(&param.attrs)?.iter().any(|a| a.name == "custom");
            }
        }
        let decorated =
            custom_parameter || attrs.iter().any(|a| ROUTE_ATTRS.contains(&a.name.as_str()));
        if attrs.iter().any(|a| a.name == "instantiate")
            && !attrs
                .iter()
                .any(|a| a.name != "instantiate" && ROUTE_ATTRS.contains(&a.name.as_str()))
        {
            return Err("Instantiate requires a Nest method decorator".into());
        }
        if (ty.trait_path.is_some() || matches!(method.vis, Visibility::Public(_)))
            && method.sig.receiver().is_some()
            && !attrs
                .iter()
                .any(|a| matches!(a.name.as_str(), "cfg" | "cfg_attr" | "inject"))
        {
            public_methods.push(name.clone());
        }
        if !decorated {
            // Do not silently leave a Nest parameter decorator for rustc to
            // misinterpret as an unrelated attribute macro.
            for arg in &method.sig.inputs {
                let attrs = match arg {
                    FnArg::Receiver(r) => &r.attrs,
                    FnArg::Typed(p) => &p.attrs,
                };
                if read_attrs(attrs)?
                    .iter()
                    .any(|a| PARAM_ATTRS.contains(&a.name.as_str()))
                {
                    return Err(format!(
                        "Nest parameter decorator on undecorated method {name}"
                    ));
                }
            }
            continue;
        }
        if method.sig.unsafety.is_some()
            || method.sig.abi.is_some()
            || method.sig.variadic.is_some()
        {
            return Err("unsafe/extern/variadic decorated methods are not supported".into());
        }
        let mut specialization =
            crate::specialization::Specialization::from_generics(&method.sig.generics, &attrs)?;
        if let Some(path) = &ty.trait_path {
            specialization.qualify_trait_self(path)?;
        }
        let mut args = Vec::new();
        let mut receiver = false;
        for arg in &mut method.sig.inputs {
            match arg {
                FnArg::Receiver(r) => {
                    // Explicit self: &Self and lifetime-qualified &self use
                    // exactly the same generated receiver. No mutable aliasing.
                    let shared = match r.ty.as_ref() {
                        syn::Type::Reference(reference) => {
                            reference.mutability.is_none()
                                && matches!(reference.elem.as_ref(), syn::Type::Path(path) if path.qself.is_none() && path.path.is_ident("Self"))
                        }
                        _ => false,
                    };
                    if !shared || r.mutability.is_some() {
                        return Err("decorated receiver must be a shared &self".into());
                    }
                    if read_attrs(&r.attrs)?
                        .iter()
                        .any(|a| PARAM_ATTRS.contains(&a.name.as_str()))
                    {
                        return Err("receiver cannot have Nest parameter attributes".into());
                    }
                    receiver = true;
                }
                FnArg::Typed(p) => {
                    let mut pa = read_attrs(&p.attrs)?
                        .into_iter()
                        .filter(|a| PARAM_ATTRS.contains(&a.name.as_str()))
                        .collect::<Vec<_>>();
                    let arg_ty =
                        specialization.argument_type(&tokens(p.ty.to_token_stream().into()))?;
                    specialization.descriptor_attributes(&mut pa)?;
                    remove_attrs(&mut p.attrs, PARAM_ATTRS);
                    args.push(Param {
                        attrs: pa,
                        ty: arg_ty,
                    });
                }
            }
        }
        remove_attrs(&mut method.attrs, ROUTE_ATTRS);
        let call_name = format!("{}{}", name, specialization.call_suffix);
        attrs.retain(|a| a.name != "instantiate");
        specialization.descriptor_attributes(&mut attrs)?;
        // `impl Trait` and explicit late-bound lifetimes cannot be named
        // in generated registration code; their runtime behavior is unchanged.
        #[cfg(feature = "swagger-response-metadata")]
        let return_type = match &method.sig.output {
            syn::ReturnType::Type(_, out) => {
                let raw = out.to_token_stream().to_string();
                if raw.contains('\'') || raw.split_whitespace().any(|word| word == "impl") {
                    None
                } else {
                    specialization
                        .argument_type(&tokens(out.to_token_stream().into()))
                        .ok()
                }
            }
            _ => None,
        };
        methods.push(Method {
            name,
            call_name,
            attrs,
            args,
            receiver,
            asynchronous: method.sig.asyncness.is_some(),
            inferred_lifecycle: inferred.is_some(),
            #[cfg(feature = "swagger-response-metadata")]
            return_type,
        });
    }
    Ok((ty, item.into_token_stream().into(), methods, public_methods, missing_parameter))
}
pub fn append(input: TokenStream, generated: String) -> ParseResult<TokenStream> {
    let mut result = input;
    result.extend(
        generated
            .parse::<TokenStream>()
            .map_err(|_| "macro expansion produced invalid Rust tokens")?,
    );
    Ok(result)
}

pub fn take_list(opts: &mut BTreeMap<String, Tokens>, name: &str) -> ParseResult<Vec<String>> {
    let Some(value) = opts.remove(name) else {
        return Ok(Vec::new());
    };
    let values = if matches!(name, "guards" | "pipes" | "interceptors" | "filters") {
        let [one] = value.as_slice() else {
            return Err("expected a bracketed enhancer list".into());
        };
        let inner = group(one, Delimiter::Bracket).ok_or("expected a bracketed enhancer list")?;
        split_enhancers(&tokens(inner.stream()))?
    } else {
        list(&value)?
    };
    Ok(values.iter().map(|t| code(t)).collect())
}
pub fn class_metadata(opts: &mut BTreeMap<String, Tokens>) -> ParseResult<Vec<String>> {
    let Some(value) = opts.remove("metadata") else {
        return Ok(vec![]);
    };
    let mut output = vec![];
    for item in list(&value)? {
        let [one] = item.as_slice() else {
            return Err("metadata entries must be (key, value) tuples".into());
        };
        let tuple = group(one, Delimiter::Parenthesis)
            .ok_or("metadata entries must be (key, value) tuples")?;
        output.push(metadata_entry(&tokens(tuple.stream()), None)?);
    }
    Ok(output)
}
fn serialize_options(args: &[TokenTree]) -> ParseResult<Tokens> {
    let mut opts = options(stream(args), None)?;
    let dto = opts.remove("type").ok_or("SerializeOptions requires type = Dto")?;
    syn::parse::<syn::TypePath>(stream(&dto)).map_err(|e| e.to_string())?;
    let dto = code(&dto);
    let mut fields = String::new();
    for (key, value) in opts {
        if !matches!(key.as_str(), "excludeExtraneousValues" | "excludePrefixes" | "groups" | "version" | "strategy") {
            return Err(format!("unknown SerializeOptions field: {key}"));
        }
        syn::parse::<syn::Expr>(stream(&value)).map_err(|e| e.to_string())?;
        fields.push_str(&format!("{key}: {},", code(&value)));
    }
    let entry = format!(r#"
        ::nest_common::CLASS_SERIALIZER_OPTIONS, {{
            static REGISTER: ::std::sync::Once = ::std::sync::Once::new();
            REGISTER.call_once(<{dto}>::register_transformer_metadata);
            ::nest_common::SerializeOptions(::nest_common::ClassSerializerContextOptions {{
                r#type: Some(::std::any::type_name::<{dto}>().to_owned()),
                {fields}
                ..::std::default::Default::default()
            }})
        }}
    "#);
    Ok(tokens(entry.parse::<TokenStream>().map_err(|e| e.to_string())?))
}

pub fn metadata_entry(args: &[TokenTree], method: Option<&str>) -> ParseResult<String> {
    let args = split(args);
    if let [entry] = args.as_slice() {
        syn::parse::<syn::Expr>(stream(entry)).map_err(|e| e.to_string())?;
        let entry = code(entry);
        return Ok(match method {
            Some(method) => format!("({entry}).forMethod({method:?})"),
            None => entry,
        });
    }
    if args.len() != 2 {
        return Err("metadata requires a string key and a MetadataValue expression".into());
    }
    // A native metadata key is a String. Accept shared string constants
    // and decorator-key expressions as well as the existing literals.
    syn::parse::<syn::Expr>(stream(&args[0]))
        .map_err(|e| format!("invalid metadata key expression: {e}"))?;
    let key = code(&args[0]);
    syn::parse::<syn::Expr>(stream(&args[1]))
        .map_err(|e| format!("invalid metadata value expression: {e}"))?;
    let val = code(&args[1]);
    let method = method
        .map(|s| format!("Some({s:?}.to_owned())"))
        .unwrap_or_else(|| "None".into());
    Ok(format!(
        "::nest_core::interfaces::module_definition_interface::NativeMetadataEntry {{ key: ::std::convert::AsRef::<str>::as_ref(&({key})).to_owned(), method: {method}, value: {val} }}"
    ))
}
pub const HOOK_ATTRS: &[&str] = &[
    "on_module_init",
    "on_module_destroy",
    "on_application_bootstrap",
    "before_application_shutdown",
    "on_application_shutdown",
];
pub fn non_route_attribute(a: &Attribute) -> bool {
    a.name == "inject"
        || a.name == "inject_property"
        || a.name == "set_metadata"
        || HOOK_ATTRS.contains(&a.name.as_str())
}

#[cfg(test)]
mod serializer_tests {
    #[test]
    fn recognizes_serializer_metadata() {
        let path: syn::Path = syn::parse_str("SerializeOptions").unwrap();
        assert_eq!(super::attribute_name(&path), "set_metadata");
    }
}
