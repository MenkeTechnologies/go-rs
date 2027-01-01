//! Type names that Go scopes or instantiates and the rest of the front end
//! reads from one flat table.
//!
//! Two rewrites of a file's token stream, run before it is parsed:
//!
//! - [`scope_local_types`] gives a `type` declared in a function body a name of
//!   its own when another declaration in the file has the same one.
//! - [`instantiate`] gives each instantiation written with concrete type
//!   arguments (`Stack[int]`, `NewMap[string, int]`) a copy of the generic
//!   declaration, and of its methods, with the arguments in place of the type
//!   parameters. What is left generic is a call whose arguments are inferred;
//!   its body runs with its type parameters erased.
//!
//! Either way the new name is [`instance_name`]'s, and the [`Instance`] says
//! what Go calls the type.

use crate::ast::{instance_name, Instance, INSTANCE_MARK};
use crate::lexer::{Tok, Token};
use crate::parser::{bracket_opens_type_params, type_spec_positions};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// An instance whose type arguments are still tokens; the parser reads them.
pub struct RawInstance {
    pub name: String,
    pub base: String,
    pub args: Vec<Vec<Token>>,
}

impl RawInstance {
    /// The finished instance, its arguments spelled by `spell`.
    pub fn spelled(&self, spell: impl Fn(&[Token]) -> Option<String>) -> Option<Instance> {
        let args = self.args.iter().map(|a| spell(a)).collect::<Option<_>>()?;
        Some(Instance {
            name: self.name.clone(),
            base: self.base.clone(),
            args,
        })
    }
}

/// What the innermost open brace of a token holds.
#[derive(Clone, Copy, PartialEq)]
enum Brace {
    /// A `struct` type's fields.
    Fields,
    /// Statements, composite literal elements, or interface methods; `case`
    /// says whether a clause's expression list is being read.
    Other { case: bool },
}

/// For each token, whether it is an identifier naming a member — a selector,
/// a struct field's declaration, or a composite literal's key — and so refers
/// to no type in scope.
fn member_names(tokens: &[Token]) -> Vec<bool> {
    let kind = |i: usize| tokens.get(i).map(|t| &t.kind);
    let mut out = vec![false; tokens.len()];
    let mut braces: Vec<Brace> = Vec::new();
    // Nesting of parentheses and brackets inside the innermost brace.
    let mut nested = vec![0usize];
    // Whether the current field declaration is still listing its names.
    let mut naming = false;
    for i in 0..tokens.len() {
        let prev = i.checked_sub(1).and_then(kind);
        match &tokens[i].kind {
            Tok::LBrace => {
                let fields = prev == Some(&Tok::Struct);
                braces.push(match fields {
                    true => Brace::Fields,
                    false => Brace::Other { case: false },
                });
                nested.push(0);
                naming = fields;
            }
            Tok::RBrace => {
                braces.pop();
                if nested.len() > 1 {
                    nested.pop();
                }
                naming = false;
            }
            Tok::LParen | Tok::LBracket => *nested.last_mut().unwrap() += 1,
            Tok::RParen | Tok::RBracket => {
                let n = nested.last_mut().unwrap();
                *n = n.saturating_sub(1);
            }
            Tok::Semi => naming = braces.last() == Some(&Brace::Fields),
            Tok::Colon if nested.last() == Some(&0) => {
                if let Some(Brace::Other { case }) = braces.last_mut() {
                    *case = false;
                }
            }
            Tok::Ident(n) if n == "case" => {
                if let Some(Brace::Other { case }) = braces.last_mut() {
                    *case = true;
                }
            }
            Tok::Ident(_) if prev == Some(&Tok::Dot) => out[i] = true,
            Tok::Ident(_) => match braces.last() {
                Some(Brace::Fields) if naming && nested.last() == Some(&0) => {
                    // An embedded type stands alone; a field name is followed
                    // by another name or by its type.
                    let closes = |t: Option<&Tok>| {
                        matches!(t, Some(Tok::Semi | Tok::RBrace | Tok::Dot | Tok::Str(_)))
                    };
                    let alone = match kind(i + 1) {
                        // `Base[int]`, not `xs [3]int`.
                        Some(Tok::LBracket) => closes(kind(group_end(tokens, i + 1))),
                        next => closes(next),
                    };
                    out[i] = !alone;
                    naming = kind(i + 1) == Some(&Tok::Comma);
                }
                Some(Brace::Other { case: false }) if nested.last() == Some(&0) => {
                    out[i] = kind(i + 1) == Some(&Tok::Colon)
                        && matches!(prev, Some(Tok::LBrace | Tok::Comma));
                }
                _ => {}
            },
            Tok::Comma if naming => {}
            _ => naming = naming && nested.last() != Some(&0),
        }
    }
    out
}

/// The index just past the bracket group opening at `open`.
fn group_end(tokens: &[Token], open: usize) -> usize {
    let mut depth = 0usize;
    for (i, t) in tokens.iter().enumerate().skip(open) {
        match t.kind {
            Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
            Tok::RParen | Tok::RBracket | Tok::RBrace => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

/// The index of the `;` (or closing bracket) ending the declaration at `from`.
fn decl_end(tokens: &[Token], from: usize) -> usize {
    let mut i = from;
    while i < tokens.len() {
        match tokens[i].kind {
            Tok::LParen | Tok::LBracket | Tok::LBrace => i = group_end(tokens, i),
            Tok::Semi | Tok::RParen | Tok::RBracket | Tok::RBrace | Tok::Eof => return i,
            _ => i += 1,
        }
    }
    i
}

/// The comma-separated items of the bracket group `open..end`.
fn group_items(tokens: &[Token], open: usize, end: usize) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let (mut start, mut i) = (open + 1, open + 1);
    while i < end {
        match tokens[i].kind {
            Tok::LParen | Tok::LBracket | Tok::LBrace => {
                i = group_end(tokens, i);
                continue;
            }
            Tok::Comma | Tok::RBracket => {
                if i > start {
                    out.push(start..i);
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

fn ident_at(tokens: &[Token], i: usize) -> Option<&str> {
    match tokens.get(i).map(|t| &t.kind) {
        Some(Tok::Ident(n)) => Some(n),
        _ => None,
    }
}

/// Rename each `type` declared in a function body whose name the file also
/// declares elsewhere, from its declaration to the end of its block.
pub fn scope_local_types(mut tokens: Vec<Token>) -> (Vec<Token>, Vec<RawInstance>) {
    let specs = type_spec_positions(&tokens);
    let mut declared: HashMap<String, usize> = HashMap::new();
    for &p in &specs {
        if let Some(n) = ident_at(&tokens, p) {
            *declared.entry(n.to_string()).or_default() += 1;
        }
    }
    let mut instances = Vec::new();
    if declared.values().all(|&n| n < 2) {
        return (tokens, instances);
    }
    let member = member_names(&tokens);
    // The closing brace of the block each token is in; `None` at top level.
    let mut block_end: Vec<Option<usize>> = vec![None; tokens.len()];
    let mut open: Vec<usize> = Vec::new();
    for i in 0..tokens.len() {
        match tokens[i].kind {
            Tok::LBrace => open.push(i),
            Tok::RBrace => {
                open.pop();
            }
            Tok::Ident(_) => block_end[i] = open.last().map(|&o| group_end(&tokens, o)),
            _ => {}
        }
    }
    // Innermost first: an inner declaration takes its uses out of the reach of
    // the outer one it shadows.
    for &p in specs.iter().rev() {
        let (Some(name), Some(end)) = (ident_at(&tokens, p).map(str::to_string), block_end[p])
        else {
            continue;
        };
        if declared.get(&name).is_none_or(|&n| n < 2) {
            continue;
        }
        let unique = format!("{name}{INSTANCE_MARK}L{}", instances.len() + 1);
        for i in p..end {
            if !member[i] && ident_at(&tokens, i) == Some(&name) {
                tokens[i].kind = Tok::Ident(unique.clone());
            }
        }
        instances.push(RawInstance {
            name: unique,
            base: name,
            args: Vec::new(),
        });
    }
    (tokens, instances)
}

/// A generic declaration: its type parameters, and the tokens after them.
struct Generic {
    params: Vec<String>,
    rest: Vec<Token>,
    is_type: bool,
    /// For a type, its methods: the receiver's tokens before and after the
    /// type's name, the names it gives the parameters, and the tokens from the
    /// receiver's `)` on.
    methods: Vec<Method>,
}

struct Method {
    receiver: Vec<Token>,
    params: Vec<String>,
    rest: Vec<Token>,
}

struct Instantiator {
    generics: HashMap<String, Generic>,
    /// The instance made for each (declaration, arguments).
    made: HashMap<String, String>,
    instances: Vec<RawInstance>,
    /// Instances whose declarations are still to be written out.
    pending: Vec<(String, String, Vec<Vec<Token>>)>,
}

/// Write out every instantiation of a top-level generic declaration whose type
/// arguments are all concrete.
pub fn instantiate(tokens: Vec<Token>) -> (Vec<Token>, Vec<RawInstance>) {
    let (generics, scopes) = collect_generics(&tokens);
    if generics.is_empty() {
        return (tokens, Vec::new());
    }
    let mut inst = Instantiator {
        generics,
        made: HashMap::new(),
        instances: Vec::new(),
        pending: Vec::new(),
    };
    let mut out = Vec::with_capacity(tokens.len());
    let mut at = 0;
    for (range, params) in scopes {
        out.extend(inst.rewrite(&tokens[at..range.start], &HashSet::new()));
        out.extend(inst.rewrite(&tokens[range.clone()], &params));
        at = range.end;
    }
    let eof = tokens.len() - usize::from(tokens.last().is_some_and(|t| t.kind == Tok::Eof));
    out.extend(inst.rewrite(&tokens[at..eof], &HashSet::new()));
    while let Some((base, name, args)) = inst.pending.pop() {
        for decl in inst.declarations(&base, &name, &args) {
            out.extend(inst.rewrite(&decl, &HashSet::new()));
        }
    }
    out.extend_from_slice(&tokens[eof..]);
    (out, inst.instances)
}

/// The generic declarations at the top level of `tokens`, and the range of each
/// declaration that has type parameters in scope, with their names.
#[allow(clippy::type_complexity)]
fn collect_generics(
    tokens: &[Token],
) -> (
    HashMap<String, Generic>,
    Vec<(Range<usize>, HashSet<String>)>,
) {
    let mut generics: HashMap<String, Generic> = HashMap::new();
    let mut methods: Vec<(String, Method)> = Vec::new();
    let mut scopes = Vec::new();
    let kind = |i: usize| tokens.get(i).map(|t| &t.kind);
    let param_names = |open: usize, end: usize| -> Vec<String> {
        group_items(tokens, open, end)
            .into_iter()
            .filter_map(|r| ident_at(tokens, r.start).map(str::to_string))
            .collect()
    };
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i].kind {
            Tok::Type => {
                let end = match kind(i + 1) {
                    Some(Tok::LParen) => group_end(tokens, i + 1),
                    _ => decl_end(tokens, i + 1),
                };
                for p in type_spec_positions(&tokens[i..end]) {
                    let p = i + p;
                    if !bracket_opens_type_params(tokens, p + 1) {
                        continue;
                    }
                    let Some(name) = ident_at(tokens, p) else {
                        continue;
                    };
                    let body = group_end(tokens, p + 1);
                    let close = decl_end(tokens, body);
                    let params = param_names(p + 1, body);
                    scopes.push((p..close, params.iter().cloned().collect()));
                    generics.insert(
                        name.to_string(),
                        Generic {
                            params,
                            rest: tokens[body..close].to_vec(),
                            is_type: true,
                            methods: Vec::new(),
                        },
                    );
                }
                i = end;
            }
            Tok::Func => {
                let end = decl_end(tokens, i + 1);
                let mut name_at = i + 1;
                if kind(i + 1) == Some(&Tok::LParen) {
                    name_at = group_end(tokens, i + 1);
                    // `(s *Stack[T])`, `(Stack[T])`
                    let bracket = (i + 2..name_at).find(|&j| kind(j) == Some(&Tok::LBracket));
                    if let Some(b) = bracket {
                        if let Some(base) = ident_at(tokens, b - 1) {
                            let params = param_names(b, group_end(tokens, b));
                            scopes.push((i..end, params.iter().cloned().collect()));
                            methods.push((
                                base.to_string(),
                                Method {
                                    receiver: tokens[i..b - 1].to_vec(),
                                    params,
                                    rest: tokens[name_at - 1..end].to_vec(),
                                },
                            ));
                        }
                    }
                } else if kind(name_at + 1) == Some(&Tok::LBracket) {
                    if let Some(name) = ident_at(tokens, name_at) {
                        let rest = group_end(tokens, name_at + 1);
                        let params = param_names(name_at + 1, rest);
                        scopes.push((i..end, params.iter().cloned().collect()));
                        generics.insert(
                            name.to_string(),
                            Generic {
                                params,
                                rest: tokens[rest..end].to_vec(),
                                is_type: false,
                                methods: Vec::new(),
                            },
                        );
                    }
                }
                i = end;
            }
            Tok::LParen | Tok::LBracket | Tok::LBrace => i = group_end(tokens, i),
            _ => i += 1,
        }
    }
    for (base, m) in methods {
        if let Some(g) = generics.get_mut(&base) {
            g.methods.push(m);
        }
    }
    (generics, scopes)
}

impl Instantiator {
    /// `tokens` with every instantiation that mentions none of the type
    /// parameters `scope` replaced by its instance's name.
    fn rewrite(&mut self, tokens: &[Token], scope: &HashSet<String>) -> Vec<Token> {
        let member = member_names(tokens);
        let mut out = Vec::with_capacity(tokens.len());
        let mut i = 0;
        while i < tokens.len() {
            let instance = match &tokens[i].kind {
                Tok::Ident(n) if !member[i] => self.instance_at(tokens, i, n, scope),
                _ => None,
            };
            match instance {
                Some((name, end)) => {
                    out.push(Token {
                        kind: Tok::Ident(name),
                        line: tokens[i].line,
                    });
                    i = end;
                }
                None => {
                    out.push(tokens[i].clone());
                    i += 1;
                }
            }
        }
        out
    }

    /// The instance named by `base[…]` at `i`, and the index past it.
    fn instance_at(
        &mut self,
        tokens: &[Token],
        i: usize,
        base: &str,
        scope: &HashSet<String>,
    ) -> Option<(String, usize)> {
        let params = self.generics.get(base)?.params.len();
        if tokens.get(i + 1)?.kind != Tok::LBracket {
            return None;
        }
        let end = group_end(tokens, i + 1);
        let items = group_items(tokens, i + 1, end);
        let in_scope = |r: &Range<usize>| {
            r.clone()
                .all(|j| !ident_at(tokens, j).is_some_and(|n| scope.contains(n)))
        };
        let opens_type = |r: &Range<usize>| {
            matches!(
                tokens[r.start].kind,
                Tok::Ident(_)
                    | Tok::Star
                    | Tok::LBracket
                    | Tok::LParen
                    | Tok::Func
                    | Tok::Chan
                    | Tok::Arrow
                    | Tok::Struct
                    | Tok::Interface
            )
        };
        if items.len() != params || !items.iter().all(|r| in_scope(r) && opens_type(r)) {
            return None;
        }
        let args: Vec<Vec<Token>> = items
            .into_iter()
            .map(|r| self.rewrite(&tokens[r], scope))
            .collect();
        let key = format!(
            "{base}[{}]",
            args.iter()
                .map(|a| arg_key(a))
                .collect::<Vec<_>>()
                .join(",")
        );
        if let Some(name) = self.made.get(&key) {
            return Some((name.clone(), end));
        }
        let name = instance_name(base, self.made.len() + 1);
        self.made.insert(key, name.clone());
        if self.generics[base].is_type {
            self.instances.push(RawInstance {
                name: name.clone(),
                base: base.to_string(),
                args: args.clone(),
            });
        }
        self.pending.push((base.to_string(), name.clone(), args));
        Some((name, end))
    }

    /// The declarations of instance `name` of `base`: the type and its methods,
    /// or the function.
    fn declarations(&self, base: &str, name: &str, args: &[Vec<Token>]) -> Vec<Vec<Token>> {
        let g = &self.generics[base];
        let line = g.rest.first().map_or(0, |t| t.line);
        let token = |kind: Tok| Token { kind, line };
        let ident = || token(Tok::Ident(name.to_string()));
        let keyword = if g.is_type { Tok::Type } else { Tok::Func };
        let mut decl = vec![token(keyword), ident()];
        decl.extend(substitute(&g.rest, &g.params, args));
        decl.push(token(Tok::Semi));
        let mut out = vec![decl];
        for m in &g.methods {
            let mut decl = m.receiver.clone();
            decl.push(ident());
            decl.extend(substitute(&m.rest, &m.params, args));
            decl.push(token(Tok::Semi));
            out.push(decl);
        }
        out
    }
}

/// An argument's identity: the predeclared aliases are the types they name.
fn arg_key(arg: &[Token]) -> String {
    let word = |t: &Token| match &t.kind {
        Tok::Ident(n) => match n.as_str() {
            "byte" => "uint8".to_string(),
            "rune" => "int32".to_string(),
            "any" => "Interface LBrace RBrace".to_string(),
            n => n.to_string(),
        },
        k => k.to_string(),
    };
    arg.iter().map(word).collect::<Vec<_>>().join(" ")
}

/// `tokens` with each type parameter replaced by its argument.
fn substitute(tokens: &[Token], params: &[String], args: &[Vec<Token>]) -> Vec<Token> {
    let member = member_names(tokens);
    let mut out = Vec::with_capacity(tokens.len());
    for (i, t) in tokens.iter().enumerate() {
        let arg = match &t.kind {
            Tok::Ident(n) if !member[i] => params.iter().position(|p| p == n),
            _ => None,
        };
        let Some(arg) = arg.and_then(|p| args.get(p)) else {
            out.push(t.clone());
            continue;
        };
        let token = |kind: &Tok| Token {
            kind: kind.clone(),
            line: t.line,
        };
        // `T(x)` converts to `(*E)(x)`, not `*E(x)`.
        let wrap = tokens.get(i + 1).is_some_and(|n| n.kind == Tok::LParen)
            && matches!(arg[0].kind, Tok::Star | Tok::Func | Tok::Chan | Tok::Arrow);
        if wrap {
            out.push(token(&Tok::LParen));
        }
        out.extend(arg.iter().map(|a| token(&a.kind)));
        if wrap {
            out.push(token(&Tok::RParen));
        }
    }
    out
}
