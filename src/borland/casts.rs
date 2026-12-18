//! Borland permits a cast of an lvalue to be an lvalue itself. Keep the
//! operand in place so clangd still diagnoses and navigates the original name.
use super::{Decl, Token, compat::replace, inline};
use crate::index::identifier;

// A preceding expression makes `&` binary or `(` a call, not a grouping.
fn unary_context(before: &[Token]) -> bool {
    before.last().is_none_or(|t| {
        matches!(
            t.text.as_str(),
            "(" | "["
                | "{"
                | "}"
                | ";"
                | ","
                | "?"
                | ":"
                | "return"
                | "else"
                | "do"
                | "="
                | "=="
                | "!="
                | "!"
                | "~"
                | "+"
                | "-"
                | "*"
                | "/"
                | "%"
                | "&&"
                | "||"
                | "|"
                | "^"
                | "|="
                | "&="
                | "^="
                | "+="
                | "-="
                | "*="
                | "/="
        )
    })
}

// Remove DOS pointer distances, not C qualifiers. Require a real type name:
// `(condition) variable = ...` is not enough evidence for a cast.
fn cast_type(words: &[Token], decls: &[Decl]) -> Option<String> {
    let mut ty = String::new();
    let mut base = false;
    for t in words {
        let word = t.text.as_str();
        match word {
            "near" | "far" | "huge" | "_near" | "_far" | "_huge" | "_seg" => continue,
            "*" if base => {
                ty.push('*');
                continue;
            }
            "const" | "volatile" => {}
            "void" | "char" | "int" | "short" | "long" | "unsigned" | "signed" | "float"
            | "double"
                if !ty.ends_with('*') =>
            {
                base = true
            }
            _ if !base && decls.iter().any(|d| d.kind == 26 && d.name == word) => base = true,
            _ => return None,
        }
        if !ty.is_empty() {
            ty.push(' ');
        }
        ty.push_str(word);
    }
    base.then_some(ty)
}

pub(super) fn project(tokens: &[Token], decls: &[Decl], lines: &mut [String]) {
    let word = |i| tokens.get(i).map_or("", |t: &Token| t.text.as_str());
    let mut directive = None;
    for (i, t) in tokens.iter().enumerate() {
        if t.text == "#" {
            let mut line = t.site.line;
            while lines
                .get(line)
                .is_some_and(|s| s.trim_end().ends_with('\\'))
            {
                line += 1;
            }
            directive = Some(line);
        }
        if t.text != "(" || directive.is_some_and(|line| t.site.line <= line) {
            continue;
        }
        let mut close = i + 1;
        while word(close) == "*" || identifier(word(close)) {
            close += 1;
        }
        if word(close) != ")" || !identifier(word(close + 1)) {
            continue;
        }
        let operand = &tokens[close + 1];
        let next = close + 2;
        let address = i > 0 && word(i - 1) == "&" && unary_context(&tokens[..i - 1]);
        let postfix = i > 0
            && word(i - 1) == "("
            && word(next) == ")"
            && matches!(word(next + 1), "++" | "--")
            && unary_context(&tokens[..i - 1]);
        // In particular, `*(T *)p = value` is already valid C. A standalone
        // assignment can also follow a semicolon-less Borland asm instruction.
        let assignment = word(next) == "="
            && (i == 0
                || matches!(word(i - 1), ";" | "{" | "}" | ":" | "else" | "do")
                || (tokens[i - 1].site.line < t.site.line
                    && tokens[..i]
                        .iter()
                        .rev()
                        .take_while(|p| p.site.line == tokens[i - 1].site.line)
                        .any(|p| matches!(p.text.as_str(), "asm" | "_asm" | "__asm" | "__asm__"))));
        if !address && !postfix && !assignment {
            continue;
        }
        let start = tokens[i - usize::from(address)].site;
        if start.line != operand.site.line {
            continue;
        }
        let Some(ty) = cast_type(&tokens[i + 1..close], decls) else {
            continue;
        };
        let mut end = operand.site;
        end.len = 0;
        let width = end.col - start.col;
        // Postfix updates must not take the address of a register variable.
        // Cast the updated expression's result, leaving its operand in place.
        if postfix && tokens[next].site.line == tokens[next + 1].site.line {
            let op = if word(next + 1) == "++" { "++)" } else { "--)" };
            replace(lines, tokens[next].site, tokens[next + 1].site, op);
            continue;
        }
        // &(T)x -> (T*)&x; (T)x -> *(T*)&x. This leaves assignment and
        // increment type checking (including the RHS) to clangd.
        let prefix = if address { "" } else { "*" };
        let cast = format!("{prefix}({ty}*)&");
        if cast.len() <= width {
            replace(lines, start, end, &cast);
        } else if address && width >= "(void*)&".len() {
            // A compact &(Alias)x is one column short. C's generic object
            // pointer conversion still requires x to be addressable.
            replace(lines, start, end, "(void*)&");
        } else if assignment {
            // A null constant already assigns directly to pointers and integers.
            if word(next + 1) == "0" && word(next + 2) == ";" {
                replace(lines, start, end, "");
            } else if ty.ends_with('*')
                && operand
                    .text
                    .strip_prefix('_')
                    .and_then(inline::register)
                    .is_some()
                && let Some(rhs) = tokens.get(next + 1)
            {
                // DOS pseudo-registers are integer objects even when loaded
                // from a pointer. Use the gap before the RHS for conversion.
                let eq = tokens[next].site;
                let mut stop = rhs.site;
                stop.len = 0;
                let conversion = "=(unsigned)";
                if eq.line == stop.line && stop.col - eq.col >= conversion.len() {
                    replace(lines, start, end, "");
                    replace(lines, eq, stop, conversion);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::borland::{Model, decl, lex};

    fn projected(source: &str) -> String {
        let mut lines: Vec<_> = source.lines().map(str::to_owned).collect();
        let tokens = lex(0, &lines);
        let analysis = decl::analyze(&tokens, Model::Medium, &Default::default());
        project(&tokens, &analysis.decls, &mut lines);
        lines.join("\n")
    }

    #[test]
    fn preserves_operand_positions_and_subscripts() {
        let source =
            "typedef void _seg *Handle;\nvoid f() { /* 水 */ take(&(Handle)a[bad], other); }";
        let output = projected(source);
        assert_eq!(output, source.replace("&(Handle)", "(void*)& "));
    }

    #[test]
    fn typed_updates_and_compact_assignments() {
        let source = "void f() {\nch |= *((unsigned char far *)p)++;\n(long)ptr = 0;\n(char *)_SI = /* comment */ s;\n}";
        let output = projected(source);
        assert!(output.contains("ch |= *((unsigned char far *)p++);"));
        assert!(output.contains("      ptr = 0;"));
        assert!(output.contains("        _SI =(unsigned)"));
        for name in ["p", "ptr", "_SI", "s;"] {
            assert_eq!(output.find(name), source.find(name));
        }
    }

    #[test]
    fn leaves_standard_c_and_unrelated_errors_alone() {
        let source = "#define SET(x) (long)x = 0;\nvoid f() {\nif (flag) ptr = 0;\n*(unsigned *)p = 0;\nmask & (unsigned)bits;\ncall((long)p)++;\n(unknown)p = 0;\n((long)call())++;\n}";
        assert_eq!(projected(source), source);
    }
}
