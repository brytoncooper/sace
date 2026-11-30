package check

import (
	"fmt"
	"go/parser"
	"go/scanner"
	"go/token"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
)

// Locate maps a 1-based line of projection p to (symbol_id, 1-based line within that symbol's
// body). A line inside the file but outside every symbol (package clause, imports, separators)
// maps to (p.ContainerID, line); identical to the Rust adapter's `project::locate`.
func Locate(p *Projection, line int) (string, int) {
	lineOf := func(b int) int {
		if b > len(p.Text) {
			b = len(p.Text)
		}
		if b < 0 {
			b = 0
		}
		return 1 + strings.Count(p.Text[:b], "\n")
	}
	for _, e := range p.Map {
		s, t := lineOf(e.StartByte), lineOf(e.EndByte)
		if t < s+1 {
			t = s + 1
		}
		if line >= s && line < t {
			if e.SymbolID != nil {
				return *e.SymbolID, line - s + 1
			}
			return nonEmpty(p.ContainerID, ModuleSym), line
		}
	}
	if line < 1 {
		line = 1
	}
	return nonEmpty(p.ContainerID, ModuleSym), line
}

// pathMap translates between snapshot paths (relative to the repository root), original files
// (under base, which may be above or below the root) and mirror files.
type pathMap struct {
	root   string // canonical repository root
	base   string // canonical module / workspace dir being mirrored
	mirror string // mirror dir (canonical)
}

// toMirror maps a snapshot path to a slash path relative to the mirror; false when it lies
// outside base.
func (pm *pathMap) toMirror(snap string) (string, bool) {
	rel, err := filepath.Rel(pm.base, filepath.Join(pm.root, filepath.FromSlash(snap)))
	if err != nil {
		return "", false
	}
	rel = filepath.ToSlash(rel)
	if rel == "." || rel == ".." || strings.HasPrefix(rel, "../") {
		return "", false
	}
	return rel, true
}

// toSnapshot maps a tool-reported file (absolute, or relative to the mirror) to a snapshot path;
// the second result is the mirror-relative path (for messages) and ok is false when the file is
// outside the repository root.
func (pm *pathMap) toSnapshot(file string) (snap, mrel string, ok bool) {
	f := filepath.FromSlash(file)
	if !filepath.IsAbs(f) {
		f = filepath.Join(pm.mirror, f)
	}
	rel, err := filepath.Rel(pm.mirror, f)
	if err != nil || rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
		return "", filepath.ToSlash(file), false
	}
	mrel = filepath.ToSlash(rel)
	s, err := filepath.Rel(pm.root, filepath.Join(pm.base, rel))
	if err != nil {
		return "", mrel, false
	}
	s = filepath.ToSlash(s)
	if s == ".." || strings.HasPrefix(s, "../") {
		return "", mrel, false
	}
	return s, mrel, true
}

// mapper turns positioned tool errors into SACE diagnostics.
type mapper struct {
	pm    *pathMap
	projs map[string]*Projection // snapshot path -> projection
}

func newMapper(pm *pathMap, projs map[string]*Projection) *mapper {
	return &mapper{pm: pm, projs: projs}
}

// at builds the diagnostic for message msg reported by tool at file:line:col (col 0 = unknown).
func (m *mapper) at(tool, file string, line, col int, msg string) Diagnostic {
	snap, mrel, ok := m.pm.toSnapshot(file)
	where := mrel
	if ok {
		where = snap
	}
	loc := fmt.Sprintf("%s:%d", where, line)
	if col > 0 {
		loc = fmt.Sprintf("%s:%d", loc, col)
	}
	text := fmt.Sprintf("%s (%s, %s)", msg, tool, loc)
	sugg := suggest(msg)
	if ok {
		if p := m.projs[snap]; p != nil {
			sid, l := Locate(p, line)
			return diag(sid, l, text, sugg)
		}
	}
	return diag(ModuleSym, line, text, sugg)
}

// unpositioned is a diagnostic with no file position.
func (m *mapper) unpositioned(tool, msg string) Diagnostic {
	return diag(ModuleSym, 1, fmt.Sprintf("%s (%s)", msg, tool), suggest(msg))
}

var suggestions = []struct {
	re   *regexp.Regexp
	hint string
}{
	{regexp.MustCompile(`imported and not used`), "remove the unused import (or use it)"},
	{regexp.MustCompile(`declared and not used`), "remove the unused variable, use it, or assign it to _"},
	{regexp.MustCompile(`does not implement .*\(missing method (\w+)\)`), "add the missing method $1 (check its receiver kind and signature)"},
	{regexp.MustCompile(`\(wrong type for method (\w+)\)`), "make method $1's signature match the interface"},
	{regexp.MustCompile(`method (\w+) has pointer receiver`), "use a pointer (&value) or give $1 a value receiver"},
	{regexp.MustCompile(`^undefined: (\S+)`), "declare $1 or import the package that defines it"},
	{regexp.MustCompile(`(not enough|too many) arguments in call`), "update the call to match the callee's current signature"},
	{regexp.MustCompile(`^cannot use .* as .* value`), "convert the value or change the declared type"},
	{regexp.MustCompile(`missing return`), "add a return statement at the end of the function"},
	{regexp.MustCompile(`redeclared in this block`), "rename one of the declarations"},
}

func suggest(msg string) string {
	for _, s := range suggestions {
		if loc := s.re.FindStringSubmatchIndex(msg); loc != nil {
			return string(s.re.ExpandString(nil, s.hint, msg, loc))
		}
	}
	return ""
}

// parseProjections parses every projected `.go` file; syntax errors are mapped to symbols.
func parseProjections(projs map[string]*Projection) []Diagnostic {
	var out []Diagnostic
	paths := make([]string, 0, len(projs))
	for p := range projs {
		paths = append(paths, p)
	}
	sort.Strings(paths)
	for _, path := range paths {
		if !strings.HasSuffix(path, ".go") {
			continue
		}
		p := projs[path]
		fset := token.NewFileSet()
		_, err := parser.ParseFile(fset, path, p.Text, parser.AllErrors|parser.SkipObjectResolution)
		if err == nil {
			continue
		}
		var list scanner.ErrorList
		if el, ok := err.(scanner.ErrorList); ok {
			list = el
		} else {
			out = append(out, diag(nonEmpty(p.ContainerID, ModuleSym), 1,
				fmt.Sprintf("syntax error: %v (go/parser, %s)", err, path), ""))
			continue
		}
		for _, e := range list {
			sid, l := Locate(p, e.Pos.Line)
			out = append(out, diag(sid, l, fmt.Sprintf("syntax error: %s (go/parser, %s:%d:%d)",
				e.Msg, path, e.Pos.Line, e.Pos.Column), ""))
		}
	}
	return out
}

// goErrLine matches `file.go:line[:col]: message` as printed by go build / go vet / go list,
// optionally prefixed with `vet: `.
var goErrLine = regexp.MustCompile(`^(?:vet: )?((?:[A-Za-z]:)?[^:\s][^:]*?\.go):(\d+)(?::(\d+))?: (.*)$`)

// parseToolOutput maps compiler-style output to diagnostics. Unpositioned output lines are
// returned separately so the caller can fail closed on them.
func (m *mapper) parseToolOutput(tool, output string) (diags []Diagnostic, other []string) {
	for _, raw := range strings.Split(output, "\n") {
		line := strings.TrimRight(raw, "\r")
		trim := strings.TrimSpace(line)
		if trim == "" || strings.HasPrefix(trim, "#") {
			continue
		}
		if mm := goErrLine.FindStringSubmatch(trim); mm != nil {
			var ln, col int
			fmt.Sscanf(mm[2], "%d", &ln)
			if mm[3] != "" {
				fmt.Sscanf(mm[3], "%d", &col)
			}
			diags = append(diags, m.at(tool, strings.TrimPrefix(mm[1], "./"), ln, col, mm[4]))
			continue
		}
		if strings.HasPrefix(line, "\t") || strings.HasPrefix(line, "    ") {
			// Continuation of the previous message (e.g. "have X / want Y").
			if n := len(diags); n > 0 {
				diags[n-1].Message += "; " + trim
				continue
			}
		}
		other = append(other, trim)
	}
	return diags, other
}

// splitPos parses a go/token position string `file:line:col` (or `file:line`).
func splitPos(pos string) (file string, line, col int, ok bool) {
	parts := strings.Split(pos, ":")
	if len(parts) < 2 {
		return "", 0, 0, false
	}
	var nums []int
	for len(parts) > 1 && len(nums) < 2 {
		var n int
		if _, err := fmt.Sscanf(parts[len(parts)-1], "%d", &n); err != nil {
			break
		}
		nums = append([]int{n}, nums...)
		parts = parts[:len(parts)-1]
	}
	if len(nums) == 0 {
		return "", 0, 0, false
	}
	line = nums[0]
	if len(nums) > 1 {
		col = nums[1]
	}
	return strings.Join(parts, ":"), line, col, true
}
