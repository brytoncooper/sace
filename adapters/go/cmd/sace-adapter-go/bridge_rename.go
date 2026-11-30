//go:build !sace_nobackends

package main

import (
	"go/ast"
	"go/parser"
	"go/scanner"
	"go/token"
	"sort"
	"strings"

	"github.com/brytoncooper/sace/adapters/go/internal/rename"
)

// renameBridge implements protocol.Renamer with internal/rename.
//
// The core passes the definition's display name as oldName: `Name`, `T.M` / `(*T).M` for
// methods, or `init#2` for repeated names. Only the bare identifier is renamed; a receiver
// qualifier (or a definition body that declares a method) selects a member rename, which the
// bridge remembers so the definition's callers are rewritten in the selector namespace too. A
// non-member caller is rewritten both unqualified (`Name`, same package) and through the import
// names it selects the target with (`pkg.Name`, other packages; locals that shadow `pkg` are
// left alone by internal/rename).
type renameBridge struct{ st *state }

func (b *renameBridge) RenameSymbolBody(body, oldName, newName string, isDefinition bool) (string, uint64, error) {
	oldBare, member := bareName(oldName)
	newBare, _ := bareName(newName)
	key := oldBare + "\x00" + newBare
	if isDefinition && !member {
		member = declaresMethod(body, oldBare)
	}
	b.st.mu.Lock()
	if isDefinition {
		b.st.members[key] = member
	} else {
		member = member || b.st.members[key]
	}
	b.st.mu.Unlock()
	opts := rename.Options{IsDefinition: isDefinition, Member: member}
	if !isDefinition && !member {
		opts.Qualifiers = selectorBases(body, oldBare)
	}
	res, err := rename.RenameSymbolBody(body, oldBare, newBare, opts)
	if err != nil {
		return "", 0, err
	}
	return res.Body, uint64(res.Replacements), nil
}

// bareName strips a display name down to the declared identifier: `(*T).M` -> `M` (member),
// `T.M` -> `M` (member), `init#2` -> `init`.
func bareName(display string) (name string, member bool) {
	name = strings.TrimSpace(display)
	if i := strings.IndexByte(name, '#'); i >= 0 {
		name = name[:i]
	}
	if i := strings.LastIndexByte(name, '.'); i >= 0 {
		return name[i+1:], true
	}
	return name, false
}

// declaresMethod reports whether body is a method declaration named name.
func declaresMethod(body, name string) bool {
	f, err := parser.ParseFile(token.NewFileSet(), "", "package p\n"+body, parser.SkipObjectResolution)
	if err != nil {
		return false
	}
	for _, d := range f.Decls {
		if fd, ok := d.(*ast.FuncDecl); ok && fd.Recv != nil && fd.Name.Name == name {
			return true
		}
	}
	return false
}

// goToken is one scanned token of a body: its byte offset, kind and literal text.
type goToken struct {
	off int
	tok token.Token
	lit string
}

// scanTokens tokenizes src (comments and literals are single tokens, so their contents are never
// mistaken for code). Scan errors are ignored: the scanner still yields the remaining tokens.
func scanTokens(src string) []goToken {
	fset := token.NewFileSet()
	file := fset.AddFile("", fset.Base(), len(src))
	var s scanner.Scanner
	s.Init(file, []byte(src), func(token.Position, string) {}, 0)
	var out []goToken
	for {
		pos, tok, lit := s.Scan()
		if tok == token.EOF {
			return out
		}
		if tok == token.SEMICOLON && lit == "\n" {
			continue // automatic semicolon
		}
		out = append(out, goToken{off: file.Offset(pos), tok: tok, lit: lit})
	}
}

// qualifiedUse is one `base.Name` selector in a body: the byte span of the whole selector.
type qualifiedUse struct {
	start, end int
	base, name string
}

// qualifiedUses lists every `base.Name` selector whose base is a plain identifier (not itself a
// selection such as `a.base.Name`) and, when names is non-nil, whose Name is in names.
func qualifiedUses(src string, names map[string]bool) []qualifiedUse {
	toks := scanTokens(src)
	var out []qualifiedUse
	for i := 0; i+2 < len(toks); i++ {
		a, dot, n := toks[i], toks[i+1], toks[i+2]
		if a.tok != token.IDENT || dot.tok != token.PERIOD || n.tok != token.IDENT {
			continue
		}
		if i > 0 && toks[i-1].tok == token.PERIOD {
			continue
		}
		if names != nil && !names[n.lit] {
			continue
		}
		out = append(out, qualifiedUse{start: a.off, end: n.off + len(n.lit), base: a.lit, name: n.lit})
	}
	return out
}

// selectorBases are the distinct identifiers X selecting name as `X.name` in src, sorted.
func selectorBases(src, name string) []string {
	seen := map[string]bool{}
	for _, u := range qualifiedUses(src, map[string]bool{name: true}) {
		seen[u.base] = true
	}
	out := make([]string, 0, len(seen))
	for b := range seen {
		out = append(out, b)
	}
	sort.Strings(out)
	return out
}
