package check

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io/fs"
	"os"
	"path"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
)

// baseInfo identifies what one mirror replicates: a module dir, or a go.work dir.
type baseInfo struct {
	dir  string // canonical original directory
	work string // canonical go.work path when in workspace mode, else ""
}

// group is the slice of one request that lands in one base.
type group struct {
	base baseInfo
	// overlay: every projection whose file lies under base (snapshot path -> projection), so a
	// nested module that the outer module uses via `replace` still sees the change.
	overlay map[string]*Projection
	// projections: overlay entries this group owns (its module / workspace is base); used for
	// seeding and diagnostic mapping.
	projections map[string]*Projection
	goFiles     []string // owned projected .go snapshot paths
	deleted     []string // owned deleted snapshot paths
	allDeleted  []string // every deleted snapshot path under base
}

func isModFile(name string) bool {
	switch name {
	case "go.mod", "go.sum", "go.work", "go.work.sum":
		return true
	}
	return false
}

// groupByBase assigns every projection / deletion to its module or workspace base.
func groupByBase(root string, projs map[string]*Projection, deleted map[string]bool) (map[string]*group, []Diagnostic) {
	var diags []Diagnostic
	// Module files the overlay creates count as existing for discovery.
	virtual := map[string]string{}
	for p, pr := range projs {
		if b := path.Base(p); b == "go.mod" || b == "go.work" {
			virtual[filepath.Join(root, filepath.FromSlash(p))] = pr.Text
		}
	}
	exists := func(f string) bool {
		if deleted[relOrEmpty(root, f)] {
			return false
		}
		if _, ok := virtual[f]; ok {
			return true
		}
		st, err := os.Stat(f)
		return err == nil && !st.IsDir()
	}
	read := func(f string) string {
		if t, ok := virtual[f]; ok {
			return t
		}
		b, _ := os.ReadFile(f)
		return string(b)
	}
	findUp := func(dir, name string) string {
		for d := dir; ; {
			if exists(filepath.Join(d, name)) {
				return d
			}
			parent := filepath.Dir(d)
			if parent == d {
				return ""
			}
			d = parent
		}
	}
	baseOf := func(snap string) (baseInfo, error) {
		dir := filepath.Dir(filepath.Join(root, filepath.FromSlash(snap)))
		mod := findUp(dir, "go.mod")
		if mod == "" {
			return baseInfo{}, errNoModule
		}
		mod = canonical(mod)
		if w := findUp(mod, "go.work"); w != "" {
			work := filepath.Join(canonical(w), "go.work")
			for _, u := range workUses(read(filepath.Join(w, "go.work"))) {
				ud := u
				if !filepath.IsAbs(ud) {
					ud = filepath.Join(filepath.Dir(work), filepath.FromSlash(ud))
				}
				if canonical(ud) == mod {
					return baseInfo{dir: filepath.Dir(work), work: work}, nil
				}
			}
		}
		return baseInfo{dir: mod}, nil
	}

	groups := map[string]*group{}
	get := func(b baseInfo) *group {
		g := groups[b.dir]
		if g == nil {
			g = &group{base: b, overlay: map[string]*Projection{}, projections: map[string]*Projection{}}
			groups[b.dir] = g
		}
		return g
	}
	for _, p := range sortedProjPaths(projs) {
		pr := projs[p]
		b, err := baseOf(p)
		if err != nil {
			if strings.HasSuffix(p, ".go") {
				diags = append(diags, diag(nonEmpty(pr.ContainerID, ModuleSym), 1,
					fmt.Sprintf("%s is not inside a Go module (no go.mod in any parent directory)", p),
					"add a go.mod (go mod init) at the module root"))
			}
			continue
		}
		g := get(b)
		g.projections[p] = pr
		if strings.HasSuffix(p, ".go") {
			g.goFiles = append(g.goFiles, p)
		}
	}
	dels := make([]string, 0, len(deleted))
	for d := range deleted {
		dels = append(dels, d)
	}
	sort.Strings(dels)
	for _, d := range dels {
		if b, err := baseOf(d); err == nil {
			g := get(b)
			g.deleted = append(g.deleted, d)
		}
	}
	// Overlay every projection / deletion under each base (not just the owned ones).
	for _, g := range groups {
		for p, pr := range projs {
			if under(g.base.dir, filepath.Join(root, filepath.FromSlash(p))) {
				g.overlay[p] = pr
			}
		}
		for _, d := range dels {
			if under(g.base.dir, filepath.Join(root, filepath.FromSlash(d))) {
				g.allDeleted = append(g.allDeleted, d)
			}
		}
	}
	return groups, diags
}

func sortedGroups(m map[string]*group) []*group {
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	out := make([]*group, len(keys))
	for i, k := range keys {
		out[i] = m[k]
	}
	return out
}

func sortedProjPaths(m map[string]*Projection) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}

func relOrEmpty(root, f string) string {
	r, err := filepath.Rel(root, f)
	if err != nil {
		return ""
	}
	return filepath.ToSlash(r)
}

// under reports whether f is dir or inside it (both clean, absolute).
func under(dir, f string) bool {
	r, err := filepath.Rel(dir, f)
	return err == nil && r != ".." && !strings.HasPrefix(r, ".."+string(filepath.Separator))
}

// stamp is the mtime+size of a tracked module file in the base tree.
type stamp struct {
	mtime int64
	size  int64
}

// mirror is one persistent replica of a base tree.
type mirror struct {
	base baseInfo
	dir  string
	// synced: the full base tree was copied by this process.
	synced bool
	// lastOverlay: mirror paths the previous call overlaid or removed.
	lastOverlay map[string]bool
	// modStamps: base module files (mirror rel) -> stamp at last copy.
	modStamps map[string]stamp
	// modGen increments whenever any module file in the mirror changes (base mtime change or a
	// different overlay); every module-dependent cache is keyed on it.
	modGen       int
	overlayModID string
	// Memoised package graph.
	graphKey string
	graph    *pkgGraph
	// Export data of packages outside the workspace modules (stdlib, dependencies), valid for
	// exportGen == modGen.
	exportGen   int
	exportCache map[string]exportEntry
}

func newMirror(scratch string, b baseInfo) *mirror {
	sum := sha256.Sum256([]byte(b.dir + "\x00" + b.work))
	return &mirror{
		base:        b,
		dir:         filepath.Join(scratch, hex.EncodeToString(sum[:8]), "src"),
		lastOverlay: map[string]bool{},
		modStamps:   map[string]stamp{},
		exportGen:   -1,
	}
}

// skipDir: directories never mirrored (VCS metadata, JS deps).
func skipDir(name string) bool {
	switch name {
	case ".git", ".hg", ".svn", ".bzr", ".jj", "node_modules", ".sace":
		return true
	}
	return false
}

// sync brings the mirror to base + overlay of g.
func (m *mirror) sync(g *group, pm *pathMap) error {
	if err := os.MkdirAll(m.dir, 0o755); err != nil {
		return err
	}
	m.dir = canonical(m.dir)
	pm.mirror = m.dir

	overlay := map[string][]byte{}
	for snap, p := range g.overlay {
		rel, ok := pm.toMirror(snap)
		if !ok {
			continue
		}
		text := []byte(p.Text)
		if b := path.Base(rel); b == "go.mod" || b == "go.work" {
			text = []byte(rewriteLocalPaths(p.Text, filepath.Join(m.base.dir, filepath.FromSlash(path.Dir(rel))), m.base.dir))
		}
		overlay[rel] = text
	}
	gone := map[string]bool{}
	for _, d := range g.allDeleted {
		if rel, ok := pm.toMirror(d); ok && overlay[rel] == nil {
			gone[rel] = true
		}
	}

	if !m.synced {
		if err := m.fullSync(overlay, gone); err != nil {
			return err
		}
		m.synced = true
		m.modGen++
	} else {
		for rel := range m.lastOverlay {
			if overlay[rel] != nil || gone[rel] {
				continue
			}
			if err := m.restore(rel); err != nil {
				return err
			}
		}
		if err := m.refreshModFiles(overlay, gone); err != nil {
			return err
		}
	}
	for rel, text := range overlay {
		if err := writeIfChanged(filepath.Join(m.dir, filepath.FromSlash(rel)), text, 0o644); err != nil {
			return err
		}
	}
	for rel := range gone {
		if err := os.Remove(filepath.Join(m.dir, filepath.FromSlash(rel))); err != nil && !os.IsNotExist(err) {
			return err
		}
	}
	// Overlaid module files are part of the module state.
	h := sha256.New()
	for _, rel := range sortedByteKeys(overlay) {
		if isModFile(path.Base(rel)) {
			fmt.Fprintf(h, "%s\x00%s\x00", rel, overlay[rel])
		}
	}
	for _, rel := range sortedBoolKeys(gone) {
		if isModFile(path.Base(rel)) {
			fmt.Fprintf(h, "-%s\x00", rel)
		}
	}
	if id := hex.EncodeToString(h.Sum(nil)); id != m.overlayModID {
		m.overlayModID = id
		m.modGen++
	}
	m.lastOverlay = map[string]bool{}
	for rel := range overlay {
		m.lastOverlay[rel] = true
	}
	for rel := range gone {
		m.lastOverlay[rel] = true
	}
	return nil
}

// fullSync copies the whole base tree (minus overlay / deletions) and removes strays.
func (m *mirror) fullSync(overlay map[string][]byte, gone map[string]bool) error {
	keep := map[string]bool{}
	scratchRoot := filepath.Dir(filepath.Dir(m.dir))
	err := filepath.WalkDir(m.base.dir, func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			if p == m.base.dir {
				return err
			}
			return nil // unreadable entry: skip, like go itself would fail on it anyway
		}
		if d.IsDir() {
			if p != m.base.dir && (skipDir(d.Name()) || under(scratchRoot, p)) {
				return filepath.SkipDir
			}
			return nil
		}
		rel, err := filepath.Rel(m.base.dir, p)
		if err != nil {
			return err
		}
		rel = filepath.ToSlash(rel)
		keep[rel] = true
		if overlay[rel] != nil || gone[rel] {
			return nil
		}
		return m.copyIn(rel)
	})
	if err != nil {
		return err
	}
	for rel := range overlay {
		keep[rel] = true
	}
	// Remove files a previous process left in a persistent (explicit) scratch dir.
	var stray []string
	_ = filepath.WalkDir(m.dir, func(p string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() {
			return nil
		}
		rel, _ := filepath.Rel(m.dir, p)
		if rel = filepath.ToSlash(rel); !keep[rel] || gone[rel] {
			stray = append(stray, p)
		}
		return nil
	})
	for _, p := range stray {
		_ = os.Remove(p)
	}
	return nil
}

// copyIn mirrors base file rel (rewriting module files) and tracks module-file stamps.
func (m *mirror) copyIn(rel string) error {
	src := filepath.Join(m.base.dir, filepath.FromSlash(rel))
	dst := filepath.Join(m.dir, filepath.FromSlash(rel))
	st, err := os.Lstat(src)
	if err != nil {
		return err
	}
	if st.Mode()&fs.ModeSymlink != 0 {
		target, err := os.Readlink(src)
		if err != nil {
			return err
		}
		if cur, err := os.Readlink(dst); err == nil && cur == target {
			return nil
		}
		_ = os.RemoveAll(dst)
		if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
			return err
		}
		return os.Symlink(target, dst)
	}
	if !st.Mode().IsRegular() {
		return nil
	}
	name := path.Base(rel)
	if isModFile(name) {
		m.modStamps[rel] = stamp{mtime: st.ModTime().UnixNano(), size: st.Size()}
	}
	if name == "go.mod" || name == "go.work" {
		b, err := os.ReadFile(src)
		if err != nil {
			return err
		}
		return writeIfChanged(dst, []byte(rewriteLocalPaths(string(b), filepath.Dir(src), m.base.dir)), st.Mode().Perm())
	}
	if dst2, err := os.Lstat(dst); err == nil && dst2.Mode().IsRegular() &&
		dst2.Size() == st.Size() && dst2.ModTime().Equal(st.ModTime()) && dst2.Mode().Perm() == st.Mode().Perm() {
		return nil
	}
	b, err := os.ReadFile(src)
	if err != nil {
		return err
	}
	if err := writeIfChanged(dst, b, st.Mode().Perm()); err != nil {
		return err
	}
	_ = os.Chmod(dst, st.Mode().Perm())
	return os.Chtimes(dst, st.ModTime(), st.ModTime())
}

// restore puts the base version of rel back (or removes it when the base has none).
func (m *mirror) restore(rel string) error {
	src := filepath.Join(m.base.dir, filepath.FromSlash(rel))
	if _, err := os.Lstat(src); err == nil {
		return m.copyIn(rel)
	}
	err := os.Remove(filepath.Join(m.dir, filepath.FromSlash(rel)))
	if err != nil && !os.IsNotExist(err) {
		return err
	}
	return nil
}

// refreshModFiles re-copies base module files whose mtime / size moved (and picks up a go.mod /
// go.work newly created at the base root), bumping modGen so caches are invalidated.
func (m *mirror) refreshModFiles(overlay map[string][]byte, gone map[string]bool) error {
	changed := false
	rels := make([]string, 0, len(m.modStamps)+4)
	for rel := range m.modStamps {
		rels = append(rels, rel)
	}
	for _, rel := range []string{"go.mod", "go.sum", "go.work", "go.work.sum"} {
		if _, ok := m.modStamps[rel]; !ok {
			rels = append(rels, rel)
		}
	}
	sort.Strings(rels)
	for _, rel := range rels {
		old, tracked := m.modStamps[rel]
		st, err := os.Stat(filepath.Join(m.base.dir, filepath.FromSlash(rel)))
		switch {
		case err != nil && tracked:
			delete(m.modStamps, rel)
			changed = true
			if overlay[rel] == nil {
				_ = os.Remove(filepath.Join(m.dir, filepath.FromSlash(rel)))
			}
		case err == nil && (!tracked || old != (stamp{st.ModTime().UnixNano(), st.Size()})):
			changed = true
			if overlay[rel] != nil || gone[rel] {
				m.modStamps[rel] = stamp{st.ModTime().UnixNano(), st.Size()}
				continue
			}
			if err := m.copyIn(rel); err != nil {
				return err
			}
		}
	}
	if changed {
		m.modGen++
	}
	return nil
}

func writeIfChanged(p string, b []byte, perm fs.FileMode) error {
	if cur, err := os.ReadFile(p); err == nil && bytes.Equal(cur, b) {
		return nil
	}
	if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
		return err
	}
	if st, err := os.Lstat(p); err == nil && st.Mode()&fs.ModeSymlink != 0 {
		_ = os.Remove(p)
	}
	if perm == 0 {
		perm = 0o644
	}
	return os.WriteFile(p, b, perm)
}

func sortedByteKeys(m map[string][]byte) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}

func sortedBoolKeys(m map[string]bool) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}

// workUses returns the `use` directory arguments of a go.work file.
func workUses(text string) []string {
	var out []string
	inBlock := false
	for _, raw := range strings.Split(text, "\n") {
		line := stripComment(raw)
		f := strings.Fields(line)
		if len(f) == 0 {
			continue
		}
		switch {
		case inBlock:
			if f[0] == ")" {
				inBlock = false
				continue
			}
			out = append(out, unquote(f[0]))
		case f[0] == "use":
			if len(f) >= 2 && f[1] == "(" {
				inBlock = true
			} else if len(f) >= 2 {
				out = append(out, unquote(f[1]))
			}
		}
	}
	return out
}

// rewriteLocalPaths makes `replace ... => ./x` and go.work `use ./x` targets that escape base
// absolute (pointing at the original tree), so they still resolve inside the mirror. Targets
// inside base are kept relative: the mirror has its own copy at the same place.
func rewriteLocalPaths(text, fileDir, base string) string {
	lines := strings.Split(text, "\n")
	block := ""
	fix := func(tok string) string {
		p := unquote(tok)
		if !(strings.HasPrefix(p, "./") || strings.HasPrefix(p, "../") || p == "." || p == ".." ||
			strings.HasPrefix(p, `.\`) || strings.HasPrefix(p, `..\`)) {
			return tok
		}
		abs := filepath.Clean(filepath.Join(fileDir, filepath.FromSlash(p)))
		if under(base, abs) {
			return tok
		}
		return strconv.Quote(abs)
	}
	for i, raw := range lines {
		code := stripComment(raw)
		f := strings.Fields(code)
		if len(f) == 0 {
			continue
		}
		directive := block
		args := f
		if block == "" {
			if f[0] != "replace" && f[0] != "use" {
				continue
			}
			directive, args = f[0], f[1:]
			if len(args) > 0 && args[0] == "(" {
				block = f[0]
				continue
			}
		} else if f[0] == ")" {
			block = ""
			continue
		}
		comment := raw[len(code):]
		changed := false
		switch directive {
		case "use":
			if len(args) >= 1 {
				if n := fix(args[0]); n != args[0] {
					args[0], changed = n, true
				}
			}
		case "replace":
			for j, a := range args {
				if a == "=>" && j+1 < len(args) {
					if n := fix(args[j+1]); n != args[j+1] {
						args[j+1], changed = n, true
					}
					break
				}
			}
		}
		if !changed {
			continue
		}
		indent := raw[:len(raw)-len(strings.TrimLeft(raw, " \t"))]
		trail := code[len(strings.TrimRight(code, " \t")):]
		if block == "" {
			lines[i] = indent + directive + " " + strings.Join(args, " ") + trail + comment
		} else {
			lines[i] = indent + strings.Join(args, " ") + trail + comment
		}
	}
	return strings.Join(lines, "\n")
}

func stripComment(s string) string {
	inQuote := false
	for i := 0; i+1 < len(s); i++ {
		switch {
		case s[i] == '"':
			inQuote = !inQuote
		case !inQuote && s[i] == '/' && s[i+1] == '/':
			return s[:i]
		}
	}
	return s
}

func unquote(s string) string {
	if u, err := strconv.Unquote(s); err == nil {
		return u
	}
	return s
}
