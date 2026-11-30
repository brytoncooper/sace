//go:build !sace_nobackends

package main

import (
	"fmt"
	"go/parser"
	"go/token"
	"path"
	"sort"
	"strings"

	"github.com/brytoncooper/sace/adapters/go/internal/project"
	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
)

// projectBridge implements protocol.Projector with internal/project.
type projectBridge struct{}

func (projectBridge) ProjectContainer(snap *protocol.Snapshot, cid protocol.ContainerID) (*protocol.ProjectedContainer, error) {
	p, err := projectGo(snap, cid)
	if err != nil {
		return nil, err
	}
	entries := make([]protocol.SymbolMapEntry, len(p.Map))
	for i, e := range p.Map {
		entries[i] = protocol.SymbolMapEntry{
			StartByte:  uint64(e.StartByte),
			EndByte:    uint64(e.EndByte),
			SymbolID:   e.SymbolID,
			LineOffset: e.LineOffset,
		}
	}
	return &protocol.ProjectedContainer{
		Files: map[string]string{p.Path: p.Text},
		Maps:  map[string][]protocol.SymbolMapEntry{p.Path: entries},
	}, nil
}

// projectGo renders Go container cid of snap with its live members.
func projectGo(snap *protocol.Snapshot, cid protocol.ContainerID) (*project.Projection, error) {
	c, ok := snap.Containers[cid]
	if !ok {
		return nil, fmt.Errorf("project_container: unknown container_id %q", cid)
	}
	if !isGo(c) {
		return nil, fmt.Errorf("project_container: %q is a %q container, not Go", cid, c.Language)
	}
	live := liveMembers(snap, cid)
	members := make([]project.Member, len(live))
	for i, sv := range live {
		members[i] = project.Member{SymbolID: sv.SymbolID, Body: sv.Body, OrderRank: sv.OrderRank}
	}
	return project.ProjectContainer(project.Container{
		ContainerID:     cid,
		Path:            c.PathMeta,
		ExternalImports: c.ExternalImports,
		Package:         fallbackPackage(snap, c),
	}, members, project.Options{})
}

// fallbackPackage names the package of a container whose header has no package clause (e.g.
// one created empty by `create_container`): a sibling file's package (test files prefer test
// siblings, so `x_test.go` joins an external `foo_test` package), else the directory name when it
// is an identifier, else `main`.
func fallbackPackage(snap *protocol.Snapshot, c protocol.Container) string {
	if packageName(c.ExternalImports) != "" {
		return ""
	}
	dir := dirOf(c.PathMeta)
	isTest := strings.HasSuffix(c.PathMeta, "_test.go")
	var same, other []string
	for _, o := range snap.Containers {
		if o.ContainerID == c.ContainerID || !isGo(o) || dirOf(o.PathMeta) != dir {
			continue
		}
		name := packageName(o.ExternalImports)
		if name == "" {
			continue
		}
		if strings.HasSuffix(o.PathMeta, "_test.go") == isTest {
			same = append(same, name)
		} else if !strings.HasSuffix(name, "_test") {
			other = append(other, name)
		}
	}
	sort.Strings(same)
	sort.Strings(other)
	switch {
	case len(same) > 0:
		return same[0]
	case len(other) > 0:
		return other[0]
	}
	if base := path.Base(dir); dir != "" && token.IsIdentifier(base) && !token.IsKeyword(base) {
		return base
	}
	return "main"
}

// packageName is the package clause name among header chunks, or "".
func packageName(header []string) string {
	for _, chunk := range header {
		f, err := parser.ParseFile(token.NewFileSet(), "", chunk, parser.PackageClauseOnly)
		if err == nil && f.Name != nil {
			return f.Name.Name
		}
	}
	return ""
}
