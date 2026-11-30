package extract

import (
	"io/fs"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

// DefaultExcludedDirs are directory names never descended into (in addition to any directory
// whose name starts with `.` or `_`, which the go tool ignores too).
var DefaultExcludedDirs = []string{
	"vendor", "node_modules", "testdata", "target", "dist",
}

// WalkOptions configures WalkGoFiles.
type WalkOptions struct {
	// ExtraExcludes are additional directory names to skip. When nil, the comma-separated
	// SACE_EXCLUDE environment variable is used.
	ExtraExcludes []string
}

// WalkGoFiles returns the repo-relative, slash-separated paths of every regular `.go` file under
// root, sorted. Symlinks and excluded directories are skipped.
func WalkGoFiles(root string, opts WalkOptions) ([]string, error) {
	excluded := map[string]bool{}
	for _, d := range DefaultExcludedDirs {
		excluded[d] = true
	}
	extra := opts.ExtraExcludes
	if extra == nil {
		extra = strings.Split(os.Getenv("SACE_EXCLUDE"), ",")
	}
	for _, d := range extra {
		if d = strings.TrimSpace(d); d != "" {
			excluded[d] = true
		}
	}
	var out []string
	err := filepath.WalkDir(root, func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		name := d.Name()
		if d.IsDir() {
			if p != root && (excluded[name] || strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_")) {
				return filepath.SkipDir
			}
			return nil
		}
		if !d.Type().IsRegular() || !strings.HasSuffix(name, ".go") ||
			strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_") {
			return nil
		}
		rel, err := filepath.Rel(root, p)
		if err != nil {
			return err
		}
		out = append(out, filepath.ToSlash(rel))
		return nil
	})
	if err != nil {
		return nil, err
	}
	sort.Strings(out)
	return out, nil
}

// FileError is a file that could not be read or parsed during ExtractRepo.
type FileError struct {
	Path  string `json:"path"`
	Line  int    `json:"line"`
	Error string `json:"error"`
}

// ExtractRepo walks root and extracts every Go file, in path order. Unparseable files are
// reported in the second result rather than aborting the walk.
func ExtractRepo(root string, opts WalkOptions) ([]*File, []FileError, error) {
	paths, err := WalkGoFiles(root, opts)
	if err != nil {
		return nil, nil, err
	}
	files := make([]*File, 0, len(paths))
	var bad []FileError
	for _, rel := range paths {
		src, err := os.ReadFile(filepath.Join(root, filepath.FromSlash(rel)))
		if err != nil {
			bad = append(bad, FileError{Path: rel, Error: err.Error()})
			continue
		}
		f, err := ExtractFile(rel, src)
		if err != nil {
			fe := FileError{Path: rel, Error: err.Error()}
			if pe, ok := err.(*ParseError); ok {
				fe.Line = pe.Line
			}
			bad = append(bad, fe)
			continue
		}
		files = append(files, f)
	}
	return files, bad, nil
}
