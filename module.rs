use crate::parser::*;
use proc_macro::TokenStream;
use quote::ToTokens;

pub(crate) fn injection_token(value: &str) -> String {
    if let Ok(syn::Type::Path(path)) = syn::parse_str::<syn::Type>(value) {
        if path.path.segments.last().is_some_and(|segment| {
            let ident = segment.ident.to_string();
            ident.starts_with(char::is_uppercase) && (ident.len() == 1 || ident.chars().any(char::is_lowercase))
        }) {
            return format!("InjectionToken::of::<{value}>()");
        }
    }
    format!("InjectionToken::from({value})")
}

fn module_import(item: &str) -> ParseResult<String> {
    let parts = tokens(item.parse::<TokenStream>().map_err(|e| e.to_string())?);
    if let [path @ .., method, args] = parts.as_slice()
        && (ident(method, "forRootAsync") || ident(method, "registerAsync"))
        && let Some(args) = group(args, proc_macro::Delimiter::Parenthesis)
        && let [object] = tokens(args.stream()).as_slice()
        && let Some(object) = group(object, proc_macro::Delimiter::Brace)
    {
        let fields = tokens(object.stream());
        if fields.len() >= 2 && punct(&fields[1], ':') && !fields.get(2).is_some_and(|v| punct(v, ':')) {
            // Parse complete expressions so commas between typed closure
            // arguments and comparisons in factory bodies are never separators.
            let Descriptor(fields) = syn::parse::<Descriptor>(stream(&[proc_macro::TokenTree::Group(object.clone())]))
                .map_err(|e| format!("invalid async module descriptor: {e}"))?;
            let mut opts = fields.into_iter().map(|(key, value)| {
                let value = value.parse::<TokenStream>().map_err(|e| e.to_string())?;
                Ok((key, tokens(value)))
            }).collect::<ParseResult<std::collections::BTreeMap<_, _>>>()?;
            let imports = take_list(&mut opts, "imports")?.iter()
                .map(|item| module_import(item)).collect::<ParseResult<Vec<_>>>()?;
            let inject = take_list(&mut opts, "inject")?.iter()
                .map(|item| factory_dependency(item)).collect::<ParseResult<Vec<_>>>()?;
            let factory = opts.remove("useFactory").ok_or("async module descriptor requires useFactory")?;
            if !opts.is_empty() {
                return Err(format!("unsupported async module options: {:?}", opts.keys()));
            }
            let factory = factory_expression(&code(&factory), inject.len(), true)?;
            return Ok(format!("ModuleDefinition::from_import({}{}({{
                let mut options = ::nest_core::interfaces::module_definition_interface::AsyncModuleOptions::useFactory(vec![{}], {factory});
                options.imports = vec![{}];
                options
            }}))", code(path), method, inject.join(","), imports.join(",")));
        }
    }
    if matches!(syn::parse_str::<syn::Expr>(item), Ok(syn::Expr::Call(_))) {
        return Ok(format!("ModuleDefinition::from_import({item})"));
    }
    if matches!(syn::parse_str::<syn::Type>(item), Ok(syn::Type::Path(_))) {
        return Ok(format!("ModuleDefinition::Forward(::nest_core::interfaces::module_definition_interface::ForwardReference::new(|| Ok(<{item} as NativeModule>::definition())))"));
    }
    syn::parse_str::<syn::Expr>(item).map_err(|e| format!("invalid module import: {e}"))?;
    Ok(format!("ModuleDefinition::from_import({item})"))
}

// Typed closures receive one Arc per dependency, in the declared inject order.
// Keep the lower-level Vec<Option<Instance>> async factory API for existing code.
fn factory_expression(value: &str, count: usize, module_options: bool) -> ParseResult<String> {
    let raw = || format!("move |args| Box::pin(({value})(args))");
    let Ok(syn::Expr::Closure(factory)) = syn::parse_str::<syn::Expr>(value) else {
        return Ok(raw());
    };
    let mut arguments = Vec::new();
    for (index, arg) in factory.inputs.iter().enumerate() {
        let syn::Pat::Type(arg) = arg else { return Ok(raw()) };
        let syn::Type::Path(path) = arg.ty.as_ref() else { return Ok(raw()) };
        let Some(mut arc) = path.path.segments.last() else { return Ok(raw()) };
        let optional = arc.ident == "Option";
        if optional {
            let syn::PathArguments::AngleBracketed(params) = &arc.arguments else { return Ok(raw()) };
            let Some(syn::GenericArgument::Type(syn::Type::Path(inner))) = params.args.first() else { return Ok(raw()) };
            arc = inner.path.segments.last().ok_or("expected Option<Arc<T>>")?;
        }
        if arc.ident != "Arc" { return Ok(raw()); }
        let syn::PathArguments::AngleBracketed(params) = &arc.arguments else { return Ok(raw()) };
        let Some(syn::GenericArgument::Type(ty)) = params.args.first() else { return Ok(raw()) };
        // A trait object is stored as an Arc inside the type-erased provider
        // instance, exactly as for #[Inject] constructor arguments.
        let mut inner = ty;
        loop {
            inner = match inner {
                syn::Type::Group(t) => &t.elem,
                syn::Type::Paren(t) => &t.elem,
                _ => break,
            };
        }
        let cast = if matches!(inner, syn::Type::TraitObject(_)) {
            format!("arg.downcast::<::std::sync::Arc<{}>>().map(|value| (*value).clone())", ty.to_token_stream())
        } else {
            format!("arg.downcast::<{}>()", ty.to_token_stream())
        };
        let resolve = format!(r#"{cast}.map_err(|_| "invalid factory dependency {index}".to_owned())"#);
        if optional {
            arguments.push(format!("args.next().flatten().map(|arg| {resolve}).transpose()?"));
        } else {
            arguments.push(format!(r#"{{
                let arg = args.next().flatten().ok_or_else(|| "missing factory dependency {index}".to_owned())?;
                {resolve}?
            }}"#));
        }
    }
    if count != arguments.len() {
        return Err("useFactory parameter count must match inject".into());
    }
    let mut call = format!("(__nest_factory)({})", arguments.join(","));
    if factory.asyncness.is_some() || matches!(&*factory.body, syn::Expr::Async(_)) {
        call.push_str(".await");
    }
    if let syn::ReturnType::Type(_, ty) = &factory.output
        && matches!(ty.as_ref(), syn::Type::Path(p) if p.path.segments.last().is_some_and(|s| s.ident == "Result")) {
        call.push_str(".map_err(|error| error.to_string())?");
    }
    let output = if module_options { "value" } else { "::std::sync::Arc::new(value) as ::nest_core::common::Instance" };
    Ok(format!("{{
        let __nest_factory = ::std::sync::Arc::new({value});
        move |args: Vec<Option<::nest_core::common::Instance>>| {{
            let __nest_factory = __nest_factory.clone();
            Box::pin(async move {{
                let mut args = args.into_iter();
                let value = {call};
                Ok({output})
            }})
        }}
    }}"))
}

fn factory_dependency(value: &str) -> ParseResult<String> {
    let ts = tokens(value.parse::<TokenStream>().map_err(|e| e.to_string())?);
    if let [name, args] = ts.as_slice()
        && ident(name, "Optional")
        && let Some(args) = group(args, proc_macro::Delimiter::Parenthesis)
    {
        let token = injection_token(&args.stream().to_string());
        return Ok(format!("::nest_core::common::Optional(::nest_core::common::Inject({token}))"));
    }
    let token = injection_token(value);
    Ok(format!("::nest_core::common::Inject({token})"))
}

// Parse the descriptor inside the attribute before the Rust expression parser
// sees it. A factory closure can itself contain commas and generic types.
fn provider_entry(item: &str) -> ParseResult<String> {
    if !item.starts_with('{') {
        if matches!(syn::parse_str::<syn::Type>(item), Ok(syn::Type::Path(_))) {
            return Ok(format!("<{item} as NativeInjectable>::provider()"));
        }
        syn::parse_str::<syn::Expr>(item).map_err(|e| format!("invalid provider: {e}"))?;
        return Ok(format!("::std::convert::Into::<::nest_core::interfaces::module_definition_interface::NativeProvider>::into({item})"));
    }
    let fields = syn::parse_str::<Descriptor>(item).map_err(|e| e.to_string())?.0;
    let token = fields.get("provide").ok_or("provider requires provide")?;
    let choices = ["useClass", "useValue", "useExisting", "useFactory"];
    let mut selected = choices.iter().filter(|key| fields.contains_key(**key));
    let kind = *selected.next().ok_or("provider requires a use* field")?;
    if selected.next().is_some() {
        return Err("provider requires exactly one use* field".into());
    }
    for key in fields.keys() {
        if key != "provide" && key != kind
            && !(kind == "useFactory" && key == "inject")
            && !(matches!(kind, "useClass" | "useFactory") && matches!(key.as_str(), "scope" | "durable"))
        {
            return Err(format!("unsupported {kind} field: {key}"));
        }
    }
    let value = &fields[kind];
    let native = "::nest_core::interfaces::module_definition_interface::NativeProvider";
    if kind == "useClass" {
        let name = syn::parse_str::<syn::ExprPath>(token).ok()
            .and_then(|p| p.path.segments.last().map(|s| s.ident.to_string()));
        let adapter = match name.as_deref() {
            Some("APP_GUARD") => Some("global_guard"),
            Some("APP_INTERCEPTOR") => Some("global_interceptor"),
            Some("APP_PIPE") => Some("global_pipe"),
            Some("APP_FILTER") => Some("global_filter"),
            _ => None,
        };
        let class = if let Some(adapter) = adapter {
            format!("{native}::{adapter}::<{value}>()")
        } else {
            let token = injection_token(token);
            format!("<{value} as NativeInjectable>::provider().with_token({token})")
        };
        let option = |key: &str| fields.get(key)
            .map_or_else(|| "None".to_owned(), |value| format!("Some({value})"));
        return Ok(format!("{class}.with_class_options({}, {})", option("scope"), option("durable")));
    }
    let token = injection_token(token);
    Ok(match kind {
        "useExisting" => {
            let existing = injection_token(value);
            format!("{native}::from(::nest_core::common::Provider::from(::nest_core::common::ExistingProvider {{ provide: {token}, useExisting: {existing} }}))")
        }
        "useValue" => format!("{native}::value({token}, \"ValueProvider\", ::std::sync::Arc::new({value}))"),
        _ => {
            let deps = fields.get("inject").map(|s| {
                let items = tokens(s.parse::<TokenStream>().map_err(|e| e.to_string())?);
                list(&items)?.iter().map(|t| {
                    factory_dependency(&code(t))
                }).collect::<ParseResult<Vec<_>>>()
            }).transpose()?.unwrap_or_default();
            let factory = factory_expression(value, deps.len(), false)?;
            let deps = deps.join(",");
            let scope = fields.get("scope").map(String::as_str).unwrap_or("::nest_core::common::Scope::DEFAULT");
            let durable = fields.get("durable").map(|v| format!("Some({v})")).unwrap_or("None".into());
            format!("{native}::from(::nest_core::common::Provider::from(::nest_core::common::FactoryProvider {{ provide: {token}, inject: vec![{deps}], useFactory: ::std::sync::Arc::new({factory}), scope: {scope}, durable: {durable} }}))")
        }
    })
}

struct Descriptor(std::collections::BTreeMap<String, String>);
impl syn::parse::Parse for Descriptor {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let content;
        syn::braced!(content in input);
        let mut fields = std::collections::BTreeMap::new();
        while !content.is_empty() {
            let key = content.parse::<syn::Ident>()?.to_string();
            content.parse::<syn::Token![:]>()?;
            let value = if key == "useClass" {
                content.parse::<syn::Type>()?.into_token_stream()
            } else {
                content.parse::<syn::Expr>()?.into_token_stream()
            };
            if fields.insert(key.clone(), value.to_string()).is_some() {
                return Err(content.error(format!("duplicate provider field {key}")));
            }
            if !content.is_empty() {
                content.parse::<syn::Token![,]>()?;
            }
        }
        Ok(Self(fields))
    }
}
pub fn expand(args: TokenStream, input: TokenStream) -> ParseResult<TokenStream> {
    let mut opts = options(args, None)?;
    let t = tokens(input.clone());
    let (attrs, n) = attributes(&t)?;
    if attrs
        .iter()
        .any(|a| a.name == "cfg" || a.name == "cfg_attr")
    {
        return Err("put cfg outside #[module]".into());
    }
    let global_attr = attr_one(&attrs, "global")?;
    if let Some(a) = global_attr {
        if !a.args.is_empty() {
            return Err("Global does not take arguments".into());
        }
        if opts.contains_key("global") {
            return Err("Global and module global option cannot be combined".into());
        }
        opts.insert("global".into(), vec![]);
    }
    let input = stream(
        &attrs
            .iter()
            .filter(|a| !matches!(a.name.as_str(), "global" | "set_metadata"))
            .flat_map(|a| a.original.clone())
            .chain(t[n..].iter().cloned())
            .collect::<Vec<_>>(),
    );
    let mut pos = n;
    if t.get(pos).is_some_and(|x| ident(x, "pub")) {
        pos += 1;
        if t.get(pos)
            .is_some_and(|x| group(x, proc_macro::Delimiter::Parenthesis).is_some())
        {
            pos += 1;
        }
    }
    if !t.get(pos).is_some_and(|x| ident(x, "struct")) {
        return Err("#[module] must annotate a struct".into());
    }
    let registration_type = RegistrationType::from_struct(input.clone())?;
    let name = &registration_type.ty;
    let injectable = match opts.remove("injectable").as_deref() {
        None => false,
        Some([]) => true,
        Some(t) => match code(t).as_str() {
            "true" => true,
            "false" => false,
            _ => return Err("injectable must be true or false".into()),
        },
    };
    let (impl_generics, mut where_clause) = registration_type.impl_parts(!injectable);
    let module_constructor = if injectable {
        where_clause = format!(
            "{}, Self: ::nest_core::interfaces::module_definition_interface::NativeInjectable",
            where_clause.trim_end().trim_end_matches(',')
        );
        "ModuleMetadata::fromInjectable::<Self>()"
    } else {
        "ModuleMetadata::new::<Self>(::std::any::type_name::<Self>())"
    };
    let mut imports = take_list(&mut opts, "imports")?
        .iter()
        .map(|item| module_import(item))
        .collect::<ParseResult<Vec<_>>>()?;
    imports.extend(take_list(&mut opts, "dynamic_imports")?);
    let mut providers = take_list(&mut opts, "providers")?
        .iter()
        .map(|item| provider_entry(item))
        .collect::<ParseResult<Vec<_>>>()?;
    providers.extend(take_list(&mut opts, "custom_providers")?);
    let controllers = take_list(&mut opts, "controllers")?
        .iter()
        .map(|t| format!("{{ fn assert_controller<T: ::nest_core::interfaces::module_definition_interface::NativeController>() {{}} assert_controller::<{t}>(); <{t} as NativeInjectable>::provider() }}"))
        .collect::<Vec<_>>();
    let mut exports = take_list(&mut opts, "exports")?
        .iter()
        .map(|t| injection_token(t))
        .collect::<Vec<_>>();
    exports.extend(take_list(&mut opts, "custom_exports")?);
    let global = match opts.remove("global").as_deref() {
        None => false,
        Some([]) => true,
        Some(t) => match code(t).as_str() {
            "true" => true,
            "false" => false,
            _ => return Err("global must be true or false".into()),
        },
    };
    let middleware_config = match opts.remove("middleware").as_deref() {
        None => "",
        Some(t) => match code(t).as_str() {
            "" | "true" => "metadata = metadata.withMiddleware::<Self>();",
            "async" => "metadata = metadata.withAsyncMiddleware::<Self>();",
            "false" => "",
            _ => return Err("middleware must be true, false or async".into()),
        },
    };
    let mut meta = class_metadata(&mut opts)?;
    for attr in attrs.iter().rev().filter(|a| a.name == "set_metadata") {
        meta.push(metadata_entry(&attr.args, None)?);
    }
    let meta = meta.join(",");
    let path = opts
        .remove("path")
        .map(|t| {
            if let Ok(p) = literal(&t) {
                return Ok(format!("vec![({p}).to_owned()]"));
            }
            let parts = list(&t)?;
            if parts.is_empty() {
                return Err("module path list cannot be empty".to_owned());
            }
            let paths = parts
                .iter()
                .map(|p| literal(p).map(|p| format!("({p}).to_owned()")))
                .collect::<ParseResult<Vec<_>>>()?;
            Ok(format!("vec![{}]", paths.join(",")))
        })
        .transpose()?
        .unwrap_or_else(|| "vec![]".into());
    if !opts.is_empty() {
        return Err(format!(
            "unsupported module options: {}",
            opts.keys().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    let generated = format!(
        r#"
        impl {impl_generics} ::nest_core::interfaces::module_definition_interface::NativeModule for {name} {where_clause} {{
            fn definition() -> ::nest_core::interfaces::module_definition_interface::ModuleDefinition {{
                use ::nest_core::interfaces::module_definition_interface::{{NativeModule, NativeInjectable, ModuleDefinition, ModuleMetadata}};
                use ::nest_core::injector::instance_wrapper::InjectionToken;
                let mut metadata = {module_constructor};
                metadata.imports = vec![{imports}];
                metadata.providers = vec![{providers}];
                metadata.controllers = vec![{controllers}];
                metadata.exports = vec![{exports}];
                metadata.global = {global};
                metadata.modulePath = {path};
                metadata.module = metadata.module.with_metadata(vec![{meta}]);
                {middleware_config}
                ModuleDefinition::static_module(metadata)
            }}
        }}
    "#,
        imports = imports.join(","),
        providers = providers.join(","),
        controllers = controllers.join(","),
        exports = exports.join(",")
    );
    append(input, generated)
}

#[cfg(test)]
mod factory_tests {
    use super::factory_expression;

    #[test]
    fn typed_factories_share_trait_objects_and_keep_concrete_dependencies() {
        let signature = "|port: Arc<dyn Store>, maybe: Option<Arc<dyn Store>>, db: Arc<Pool>| async move { (port, maybe, db) }";
        for options in [false, true] {
            let generated = factory_expression(signature, 3, options).unwrap();
            syn::parse_str::<syn::Expr>(&generated).unwrap();
            let compact = generated.replace(' ', "");
            assert_eq!(compact.matches("downcast::<::std::sync::Arc<dynStore>>").count(), 2);
            assert!(compact.contains("downcast::<Pool>"));
            assert!(compact.contains(".transpose()?"));
            assert!(compact.contains("(*value).clone()"));
        }
    }
}
