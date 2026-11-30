//! Laravel Blade directive table: which `@word`s open, branch, close or stand alone.
//!
//! Only directives Laravel itself (and Livewire) ships are known; every other `@word` (CSS
//! `@media`, Alpine `@click`, e-mail addresses, custom directives) is plain text, so balance
//! checks never reject what Blade would not compile as a block.

/// What one Blade directive occurrence does to the directive stack. Block-opening variants
/// carry the lowercase names (without `@`) of the directives that close them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// `@if`, `@unless`, `@isset`, `@auth`, `@can`, `@switch`, ...: branches may differ.
    Conditional(&'static [&'static str]),
    /// `@foreach`, `@forelse`, `@for`, `@while`: the body repeats.
    Loop(&'static [&'static str]),
    /// `@section`, `@push`, `@slot`, `@component`, `@once`, ...: the body is captured as a
    /// unit, so markup opened inside must close inside.
    Capture(&'static [&'static str]),
    /// `@verbatim` and block `@php`: the body is not Blade.
    Raw(&'static [&'static str]),
    /// `@else`, `@elseif`, `@case`, `@default`, `@empty` (inside `@forelse`), `@elsecan`, ...
    Branch,
    /// `@endif`, `@endsection`, `@show`, `@stop`, ...
    Close,
    /// `@extends`, `@include`, `@yield`, `@csrf`, two-argument `@section('a', 'b')`, ...
    Inline,
    /// Not a Blade directive: plain text.
    Unknown,
}

impl Role {
    /// Role of directive `name` (case-insensitive, without `@`) with parenthesized argument
    /// text `args` (`None` when the directive has no `( ... )`).
    pub fn of(name: &str, args: Option<&str>) -> Self {
        let lower = name.to_ascii_lowercase();
        let n = args.map_or(0, Self::arg_count);
        match lower.as_str() {
            "if" | "hassection" | "sectionmissing" => Self::Conditional(&["endif"]),
            "unless" => Self::Conditional(&["endunless"]),
            "isset" => Self::Conditional(&["endisset"]),
            "empty" if args.is_some() => Self::Conditional(&["endempty"]),
            "auth" => Self::Conditional(&["endauth"]),
            "guest" => Self::Conditional(&["endguest"]),
            "production" => Self::Conditional(&["endproduction"]),
            "env" => Self::Conditional(&["endenv"]),
            "can" => Self::Conditional(&["endcan"]),
            "cannot" => Self::Conditional(&["endcannot"]),
            "canany" => Self::Conditional(&["endcanany"]),
            "error" => Self::Conditional(&["enderror"]),
            "session" => Self::Conditional(&["endsession"]),
            "switch" => Self::Conditional(&["endswitch"]),
            "foreach" => Self::Loop(&["endforeach"]),
            "forelse" => Self::Loop(&["endforelse"]),
            "for" => Self::Loop(&["endfor"]),
            "while" => Self::Loop(&["endwhile"]),
            "section" | "slot" | "push" | "prepend" if n >= 2 => Self::Inline,
            "section" => Self::Capture(&["endsection", "show", "stop", "overwrite", "append"]),
            "slot" => Self::Capture(&["endslot"]),
            "push" => Self::Capture(&["endpush"]),
            "prepend" => Self::Capture(&["endprepend"]),
            "pushonce" => Self::Capture(&["endpushonce"]),
            "prependonce" => Self::Capture(&["endprependonce"]),
            "pushif" => Self::Capture(&["endpushif"]),
            "component" => Self::Capture(&["endcomponent"]),
            "componentfirst" => Self::Capture(&["endcomponentfirst"]),
            "fragment" => Self::Capture(&["endfragment"]),
            "once" => Self::Capture(&["endonce"]),
            "teleport" => Self::Capture(&["endteleport"]),
            "script" => Self::Capture(&["endscript"]),
            "assets" => Self::Capture(&["endassets"]),
            "verbatim" => Self::Raw(&["endverbatim"]),
            "php" if args.is_some() => Self::Inline,
            "php" => Self::Raw(&["endphp"]),
            "else" | "elseif" | "elsecan" | "elsecannot" | "elsecanany" | "elseauth"
            | "elseguest" | "case" | "default" | "empty" => Self::Branch,
            "endif" | "endunless" | "endisset" | "endempty" | "endauth" | "endguest"
            | "endproduction" | "endenv" | "endcan" | "endcannot" | "endcanany" | "enderror"
            | "endsession" | "endswitch" | "endforeach" | "endforelse" | "endfor" | "endwhile"
            | "endsection" | "show" | "stop" | "overwrite" | "append" | "endslot" | "endpush"
            | "endprepend" | "endpushonce" | "endprependonce" | "endpushif" | "endcomponent"
            | "endcomponentfirst" | "endfragment" | "endonce" | "endteleport" | "endscript"
            | "endassets" | "endverbatim" | "endphp" => Self::Close,
            "extends"
            | "include"
            | "includeif"
            | "includewhen"
            | "includeunless"
            | "includefirst"
            | "includeisolated"
            | "each"
            | "yield"
            | "stack"
            | "props"
            | "aware"
            | "csrf"
            | "method"
            | "json"
            | "js"
            | "vite"
            | "vitereactrefresh"
            | "livewire"
            | "livewirestyles"
            | "livewirescripts"
            | "livewirescriptconfig"
            | "lang"
            | "choice"
            | "inject"
            | "use"
            | "break"
            | "continue"
            | "dump"
            | "dd"
            | "class"
            | "style"
            | "checked"
            | "selected"
            | "disabled"
            | "readonly"
            | "required"
            | "parent"
            | "entangle"
            | "this" => Self::Inline,
            _ => Self::Unknown,
        }
    }

    /// Whether this is a real Blade directive (anything but [`Role::Unknown`]).
    pub fn is_known(self) -> bool {
        self != Self::Unknown
    }

    /// Lowercase names of the directives that close this block, or `None` when this
    /// occurrence does not open a block.
    pub fn closers(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Conditional(c) | Self::Loop(c) | Self::Capture(c) | Self::Raw(c) => Some(c),
            Self::Branch | Self::Close | Self::Inline | Self::Unknown => None,
        }
    }

    /// Number of top-level, comma-separated arguments in `args` (the text between the
    /// directive's parentheses): `'a'` is 1, `'a', ['b' => 1]` is 2, blank is 0.
    pub fn arg_count(args: &str) -> usize {
        if args.trim().is_empty() {
            return 0;
        }
        let mut depth = 0usize;
        let mut quote: Option<char> = None;
        let mut escaped = false;
        let mut count = 1;
        for c in args.chars() {
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
                continue;
            }
            match c {
                '\'' | '"' => quote = Some(c),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => count += 1,
                _ => {}
            }
        }
        count
    }

    /// Top-level arguments of `args` that are a single quoted string literal, unquoted, in
    /// order: `('layouts.app')` gives `["layouts.app"]`, `($ok, 'view', ['a' => 'b'])` gives
    /// `["view"]`.
    pub fn string_args(args: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut depth = 0usize;
        let mut quote: Option<char> = None;
        let mut escaped = false;
        let mut current = String::new();
        let mut literal: Option<String> = None;
        let mut other = false;
        let mut finish = |literal: &mut Option<String>, other: &mut bool| {
            if let Some(s) = literal.take()
                && !*other
            {
                out.push(s);
            }
            *other = false;
        };
        for c in args.chars() {
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                    current.push(c);
                } else if c == '\\' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                    if depth == 0 {
                        if literal.is_some() {
                            other = true;
                        }
                        literal = Some(std::mem::take(&mut current));
                    }
                } else {
                    current.push(c);
                }
                continue;
            }
            match c {
                '\'' | '"' => {
                    quote = Some(c);
                    current.clear();
                }
                '(' | '[' | '{' => {
                    depth += 1;
                    if depth == 1 {
                        other = true;
                    }
                }
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => finish(&mut literal, &mut other),
                c if c.is_whitespace() => {}
                _ if depth == 0 => other = true,
                _ => {}
            }
        }
        finish(&mut literal, &mut other);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_inline_and_branch_roles() {
        assert_eq!(Role::of("if", Some("$a")), Role::Conditional(&["endif"]));
        assert_eq!(Role::of("ENDIF", None), Role::Close);
        assert!(matches!(
            Role::of("section", Some("'content'")),
            Role::Capture(_)
        ));
        assert_eq!(Role::of("section", Some("'title', 'Home'")), Role::Inline);
        assert_eq!(Role::of("php", Some("$x = 1")), Role::Inline);
        assert!(matches!(Role::of("php", None), Role::Raw(_)));
        assert!(matches!(
            Role::of("empty", Some("$xs")),
            Role::Conditional(_)
        ));
        assert_eq!(Role::of("empty", None), Role::Branch);
        assert_eq!(
            Role::of("pushOnce", Some("'js'")),
            Role::Capture(&["endpushonce"])
        );
        assert_eq!(Role::of("media", None), Role::Unknown);
        assert_eq!(Role::of("click", None), Role::Unknown);
        assert!(Role::of("show", None).is_known());
        assert_eq!(
            Role::of("section", Some("'a'")).closers(),
            Some(&["endsection", "show", "stop", "overwrite", "append"][..])
        );
        assert_eq!(Role::Inline.closers(), None);
    }

    #[test]
    fn argument_helpers() {
        assert_eq!(Role::arg_count(""), 0);
        assert_eq!(Role::arg_count("'a'"), 1);
        assert_eq!(Role::arg_count("'a', ['b' => 1, 'c' => 2]"), 2);
        assert_eq!(Role::arg_count("'it''s, fine'"), 1);
        assert_eq!(Role::string_args("'layouts.app'"), ["layouts.app"]);
        assert_eq!(
            Role::string_args("$ok, 'partials.nav', ['a' => 'b']"),
            ["partials.nav"]
        );
        assert_eq!(Role::string_args("\"x\\\"y\""), ["x\"y"]);
        assert!(Role::string_args("$view").is_empty());
        assert!(Role::string_args("'a' . $b").is_empty());
    }
}
