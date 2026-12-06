// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The procedural macros of `kestrel-rfl`, under the names Linux's Rust
//! drivers use.
//!
//! Linux writes its macros with `syn` and `quote`. Kestrel takes no crates
//! from outside, so these walk the compiler's token trees directly. They
//! cover the forms drivers use; a form they do not understand is passed
//! through, and the compiler then reports it where it is written.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;

use proc_macro::{Delimiter, Group, Ident, Punct, Spacing, Span, TokenStream, TokenTree};

/// `format_args!` with every argument wrapped in `kernel::fmt::Adapter`,
/// including the names a format string captures (`"{name}"`). The
/// adapter is what lets `kernel::fmt::Display` be implemented for types
/// from elsewhere, such as `core::ffi::CStr`.
#[proc_macro]
pub fn fmt(input: TokenStream) -> TokenStream {
    let mut tokens = input.into_iter();
    let Some(first) = tokens.next() else {
        return parse("::core::format_args!()");
    };
    let span = first.span();
    let mut names = match &first {
        TokenTree::Literal(literal) => captured_names(&literal.to_string()),
        _ => BTreeSet::new(),
    };

    let mut out: Vec<TokenTree> = vec![first];
    let rest: Vec<TokenTree> = tokens.collect();
    for argument in rest.split(|token| is_punct(token, ',')) {
        if argument.is_empty() {
            continue;
        }
        out.push(punct(','));
        // `name = expression`: the name stays, the expression is wrapped.
        let named = matches!(argument, [TokenTree::Ident(_), eq, ..] if is_lone_eq(eq));
        let expression = if named {
            let TokenTree::Ident(name) = &argument[0] else {
                unreachable!()
            };
            names.remove(&name.to_string());
            out.extend(argument[..2].iter().cloned());
            &argument[2..]
        } else {
            argument
        };
        out.extend(adapted(expression.iter().cloned().collect(), span));
    }
    for name in names {
        let ident = Ident::new(&name, span);
        out.push(punct(','));
        out.push(TokenTree::Ident(ident.clone()));
        out.push(punct('='));
        out.extend(adapted(TokenStream::from(TokenTree::Ident(ident)), span));
    }

    let mut result = parse("::core::format_args!");
    result.extend([TokenTree::Group(Group::new(
        Delimiter::Parenthesis,
        out.into_iter().collect(),
    ))]);
    result
}

/// `::kernel::fmt::Adapter(&(expression))`.
fn adapted(expression: TokenStream, span: Span) -> Vec<TokenTree> {
    let mut reference = TokenStream::from(punct('&'));
    reference.extend([TokenTree::Group(Group::new(
        Delimiter::Parenthesis,
        expression,
    ))]);
    let mut tokens: Vec<TokenTree> = parse("::kernel::fmt::Adapter")
        .into_iter()
        .map(|mut token| {
            token.set_span(span);
            token
        })
        .collect();
    tokens.push(TokenTree::Group(Group::new(
        Delimiter::Parenthesis,
        reference,
    )));
    tokens
}

/// The identifiers a format string literal captures: `{name}`,
/// `{name:?}`, but not `{}`, `{0}` or an escaped `{{`.
fn captured_names(literal: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    // Strip the quotes of a plain or raw string literal.
    let text = literal.trim_start_matches('r').trim_matches('#');
    let Some(mut text) = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) else {
        return names;
    };
    while let Some((_, rest)) = text.split_once('{') {
        text = rest;
        if let Some(rest) = text.strip_prefix('{') {
            text = rest;
            continue;
        }
        if let Some((inside, rest)) = text.split_once('}') {
            text = rest;
            let name = inside
                .split_once(':')
                .map_or(inside, |(name, _)| name)
                .trim();
            let identifier = name
                .chars()
                .next()
                .is_some_and(|c| c.is_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_alphanumeric() || c == '_');
            if identifier {
                names.insert(name.to_string());
            }
        }
    }
    names
}

/// Remove the `#[pin]` markers from a structure's fields.
///
/// In Linux, `#[pin_data]` makes a structure initialisable in place, with
/// the marked fields structurally pinned. `kestrel-rfl` builds values
/// first and pins them afterwards (see `kernel::init`), which needs no
/// help from the structure, so the markers only have to go.
///
/// Linux's macro also gives the structure a pin projection, which reads
/// every field. A field that a driver only keeps alive (a parent device
/// reference, say) is then not reported as never read; a hidden method
/// that borrows every field does the same here.
#[proc_macro_attribute]
pub fn pin_data(_arguments: TokenStream, item: TokenStream) -> TokenStream {
    let tokens: Vec<TokenTree> = item.into_iter().collect();
    let mut fields = Vec::new();
    let mut out: TokenStream = tokens
        .iter()
        .cloned()
        .map(|token| match token {
            TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => {
                fields = field_names(group.stream());
                let mut inner = Group::new(Delimiter::Brace, without_pin(group.stream()));
                inner.set_span(group.span());
                TokenTree::Group(inner)
            }
            other => other,
        })
        .collect();
    if let Some(reader) = field_reader(&tokens, &fields) {
        out.extend(reader);
    }
    out
}

/// The names of a brace structure's fields: the identifier before each
/// top-level `:` that starts a field.
fn field_names(fields: TokenStream) -> Vec<String> {
    let tokens: Vec<TokenTree> = fields.into_iter().collect();
    let mut names = Vec::new();
    let mut at_start = true;
    let mut depth = 0i32;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            TokenTree::Punct(p) if p.as_char() == '<' => depth += 1,
            TokenTree::Punct(p) if p.as_char() == '>' && depth > 0 && !is_arrow(&tokens, index) => {
                depth -= 1
            }
            TokenTree::Punct(p) if p.as_char() == ',' && depth == 0 => at_start = true,
            TokenTree::Punct(p)
                if p.as_char() == ':'
                    && depth == 0
                    && at_start
                    && p.spacing() == Spacing::Alone =>
            {
                if let Some(TokenTree::Ident(name)) = index.checked_sub(1).map(|i| &tokens[i]) {
                    names.push(name.to_string());
                }
                at_start = false;
            }
            _ => {}
        }
    }
    names
}

/// `impl<params> Name<args> where ... { fn ..(&self) { let _ = (&self.a, ...); } }`
/// for a structure with named fields; `None` for anything else.
fn field_reader(tokens: &[TokenTree], fields: &[String]) -> Option<TokenStream> {
    if fields.is_empty() {
        return None;
    }
    let struct_at = tokens
        .iter()
        .position(|token| matches!(token, TokenTree::Ident(i) if i.to_string() == "struct"))?;
    let TokenTree::Ident(name) = tokens.get(struct_at + 1)? else {
        return None;
    };
    let body_at = tokens.iter().position(
        |token| matches!(token, TokenTree::Group(g) if g.delimiter() == Delimiter::Brace),
    )?;
    // The generics: from a `<` right after the name to its matching `>`.
    let mut params = Vec::new();
    let mut after = struct_at + 2;
    if tokens.get(after).is_some_and(|token| is_punct(token, '<')) {
        let mut depth = 0;
        for (index, token) in tokens.iter().enumerate().skip(after) {
            if is_punct(token, '<') {
                depth += 1;
            } else if is_punct(token, '>') && !is_arrow(tokens, index) {
                depth -= 1;
                if depth == 0 {
                    params = tokens[after + 1..index].to_vec();
                    after = index + 1;
                    break;
                }
            }
        }
    }
    let where_clause: TokenStream = tokens[after..body_at].iter().cloned().collect();
    // The arguments: each parameter without its bounds or default, and
    // without `const`.
    let mut arguments = Vec::new();
    for param in split_top_level(&params) {
        let mut param = param.as_slice();
        if matches!(param.first(), Some(TokenTree::Ident(i)) if i.to_string() == "const") {
            param = &param[1..];
        }
        let end = param
            .iter()
            .position(|token| is_punct(token, ':') || is_punct(token, '='))
            .unwrap_or(param.len());
        arguments.push(
            param[..end]
                .iter()
                .cloned()
                .collect::<TokenStream>()
                .to_string(),
        );
    }
    let params: TokenStream = params.into_iter().collect();
    let reads: Vec<String> = fields
        .iter()
        .map(|field| format!("&self.{field}"))
        .collect();
    let source = format!(
        "impl<{params}> {name}<{}> {where_clause} {{ \
            #[doc(hidden)] #[allow(dead_code)] \
            fn __pin_data_read_fields(&self) {{ let _ = ({},); }} \
        }}",
        arguments.join(", "),
        reads.join(", "),
    );
    source.parse().ok()
}

/// Whether the `>` at `index` ends a `->`.
fn is_arrow(tokens: &[TokenTree], index: usize) -> bool {
    matches!(index.checked_sub(1).map(|i| &tokens[i]),
        Some(TokenTree::Punct(p)) if p.as_char() == '-' && p.spacing() == Spacing::Joint)
}

/// `tokens` split at its top-level commas (not inside `<...>`).
fn split_top_level(tokens: &[TokenTree]) -> Vec<Vec<TokenTree>> {
    let mut parts = vec![Vec::new()];
    let mut depth = 0i32;
    for (index, token) in tokens.iter().enumerate() {
        if is_punct(token, '<') {
            depth += 1;
        } else if is_punct(token, '>') && !is_arrow(tokens, index) {
            depth -= 1;
        } else if is_punct(token, ',') && depth == 0 {
            parts.push(Vec::new());
            continue;
        }
        parts.last_mut().expect("never empty").push(token.clone());
    }
    parts.retain(|part| !part.is_empty());
    parts
}

fn without_pin(fields: TokenStream) -> TokenStream {
    let tokens: Vec<TokenTree> = fields.into_iter().collect();
    let mut out = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        let is_pin = is_punct(&tokens[index], '#')
            && matches!(tokens.get(index + 1), Some(TokenTree::Group(group))
                if group.delimiter() == Delimiter::Bracket
                    && group.stream().to_string().trim() == "pin");
        if is_pin {
            index += 2;
        } else {
            out.push(tokens[index].clone());
            index += 1;
        }
    }
    out.into_iter().collect()
}

/// `impl PinnedDrop for T { fn drop(self: Pin<&mut Self>) { ... } }` also
/// becomes `T`'s `Drop`, which calls it.
#[proc_macro_attribute]
pub fn pinned_drop(_arguments: TokenStream, item: TokenStream) -> TokenStream {
    let tokens: Vec<TokenTree> = item.clone().into_iter().collect();
    let trait_at = tokens
        .iter()
        .position(|token| matches!(token, TokenTree::Ident(i) if i.to_string() == "PinnedDrop"));
    let for_at = trait_at.and_then(|at| {
        tokens[at..]
            .iter()
            .position(|token| matches!(token, TokenTree::Ident(i) if i.to_string() == "for"))
            .map(|offset| at + offset)
    });
    let (Some(trait_at), Some(for_at), Some(TokenTree::Group(_))) =
        (trait_at, for_at, tokens.last())
    else {
        // Not the expected shape: leave it to the compiler to complain.
        return item;
    };
    // `impl<...>` up to the trait, then everything from `for` to the body
    // (the type and any `where` clause).
    let mut drop: Vec<TokenTree> = tokens[..trait_at].to_vec();
    drop.extend(parse("::core::ops::Drop"));
    drop.extend(tokens[for_at..tokens.len() - 1].iter().cloned());
    drop.push(TokenTree::Group(Group::new(
        Delimiter::Brace,
        parse(
            "fn drop(&mut self) { \
             ::kernel::init::PinnedDrop::drop(::core::pin::Pin::new(self)) }",
        ),
    )));
    let mut out = item;
    out.extend(drop);
    out
}

/// Linux's `#[vtable]`: on a trait, a `HAS_NAME` constant, false, for
/// each method; on an implementation, the same constant set to true for
/// each method it defines. Callers use the constants to tell which
/// optional methods a driver provides.
#[proc_macro_attribute]
pub fn vtable(_arguments: TokenStream, item: TokenStream) -> TokenStream {
    let mut tokens: Vec<TokenTree> = item.into_iter().collect();
    let is_trait = tokens
        .iter()
        .any(|token| matches!(token, TokenTree::Ident(i) if i.to_string() == "trait"));
    let Some(TokenTree::Group(body)) = tokens.last().cloned() else {
        return tokens.into_iter().collect();
    };
    let inner: Vec<TokenTree> = body.stream().into_iter().collect();
    let mut defined = BTreeSet::new();
    let mut methods = Vec::new();
    for pair in inner.windows(2) {
        if let [TokenTree::Ident(keyword), TokenTree::Ident(name)] = pair {
            match keyword.to_string().as_str() {
                "fn" => methods.push(name.to_string()),
                "const" => {
                    defined.insert(name.to_string());
                }
                _ => {}
            }
        }
    }
    let mut extra = String::new();
    if !defined.contains("USE_VTABLE_ATTR") {
        extra.push_str("const USE_VTABLE_ATTR: () = ();");
    }
    for method in methods {
        let constant = format!("HAS_{}", method.to_uppercase());
        if !defined.contains(&constant) {
            extra.push_str(&format!("const {constant}: bool = {};", !is_trait));
        }
    }
    let mut stream = body.stream();
    stream.extend(parse(&extra));
    let mut group = Group::new(Delimiter::Brace, stream);
    group.set_span(body.span());
    *tokens.last_mut().unwrap() = TokenTree::Group(group);
    tokens.into_iter().collect()
}

fn parse(source: &str) -> TokenStream {
    source.parse().expect("the macro's own tokens parse")
}

fn punct(character: char) -> TokenTree {
    TokenTree::Punct(Punct::new(character, Spacing::Alone))
}

fn is_punct(token: &TokenTree, character: char) -> bool {
    matches!(token, TokenTree::Punct(p) if p.as_char() == character)
}

/// A lone `=` (not part of `==`, `=>`, `<=` and the like).
fn is_lone_eq(token: &TokenTree) -> bool {
    matches!(token, TokenTree::Punct(p) if p.as_char() == '=' && p.spacing() == Spacing::Alone)
}
