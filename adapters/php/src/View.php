<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

use PhpParser\Node;
use PhpParser\Node\Stmt;

/**
 * Read-only view over a wire snapshot (often a closure slice): members in projection order,
 * the projected text of each container, name-resolved ASTs per symbol, and the project's
 * class / function / constant indexes.
 */
final class View
{
    public string $snapshotId;
    /** @var array<string, array> */
    public array $symbols;
    /** @var array<string, array> */
    public array $containers;
    /** @var array<string, list<string>> */
    public array $psr4;
    public ?string $repoRoot;

    /** @var array<string, list<array>> */
    private array $members = [];
    /** @var array<string, array> */
    private array $projections = [];
    /** @var array<string, array> */
    private array $parsed = [];
    private ?array $index = null;
    /** @var array<string, ?ClassInfo> lower-case FQCN + "\0" + declaring symbol id => ClassInfo */
    private array $classInfos = [];
    /** @var array<string, true> lower-case class names created with `class_alias()` */
    public array $aliases = [];

    /** Name kinds of the index; every one keeps all its declarers in `alts` for package scoping. */
    private const KINDS = ['classes', 'functions', 'constants', 'methods'];

    /** @var array<string, string> repo-relative directory => Composer package root it belongs to */
    private array $packageOfDir = [];
    /** @var array<string, array<string, list<string>>> package root => PSR-4 map seen from inside it */
    private array $packagePsr4 = [];

    /**
     * Process-wide name => symbol id knowledge per repo root, learned from every import and
     * snapshot this sidecar saw. SACE hands adapters closure slices, so a body that starts
     * using a class outside the slice still gets its edge (and thus `callers` / `rename_symbol`
     * coverage) from here.
     *
     * `alts` keeps every symbol a class / method / function / constant name was seen declared by
     * (symbol id => container path), so a monorepo whose Composer packages declare the same name
     * still resolves an out-of-slice name to the copy in the referencing file's own package.
     *
     * @var array<string, array{classes: array<string, string>, functions: array<string, string>, constants: array<string, string>, methods: array<string, string>, alts: array<string, array<string, array<string, string>>>}>
     */
    private static array $known = [];

    /**
     * Method body hash => FQCN of the class it belongs to and the package scope (`scopeRoot`) that
     * declares it, for every method symbol this process has seen. `rename_symbol_body` gets a bare
     * body, and needs its class to type `$this`.
     *
     * @var array<string, array{fqcn: string, scope: string}>
     */
    private static array $bodyHosts = [];

    /**
     * Last ClassInfo built for each class, per package scope (`scopeRoot`) that declares it: two
     * packages of a monorepo declaring the same FQCN never see each other's hierarchy.
     *
     * @var array<string, array<string, ClassInfo>> scope root => lower-case FQCN => ClassInfo
     */
    private static array $learnedClasses = [];

    /** Full imports see the whole repo: out-of-snapshot lookups are off there. */
    public bool $complete = false;

    public function __construct(array $snapshot, ?string $repoRoot)
    {
        $this->snapshotId = (string) ($snapshot['snapshot_id'] ?? '');
        $this->symbols = is_array($snapshot['symbols'] ?? null) ? $snapshot['symbols'] : [];
        $this->containers = is_array($snapshot['containers'] ?? null) ? $snapshot['containers'] : [];
        $this->repoRoot = $repoRoot;
        $this->psr4 = Composer::psr4($repoRoot);
        foreach ($this->containers as $cid => $_) {
            $this->members[(string) $cid] = [];
        }
        foreach ($this->symbols as $sid => $sv) {
            $cid = (string) ($sv['container_id'] ?? '');
            if (($sv['alive'] ?? false) && isset($this->members[$cid])) {
                $this->members[$cid][] = $sv;
            }
        }
        foreach ($this->members as &$list) {
            usort($list, static fn ($a, $b) => ((int) ($a['order_rank'] ?? 0)) <=> ((int) ($b['order_rank'] ?? 0)) ?: strcmp((string) $a['symbol_id'], (string) $b['symbol_id']));
        }
        unset($list);
    }

    public function isPhp(string $cid): bool
    {
        return ($this->containers[$cid]['language'] ?? '') === Model::LANGUAGE;
    }

    /** @return list<array> live members, projection order */
    public function members(string $cid): array
    {
        return $this->members[$cid] ?? [];
    }

    /** Namespace a container with no header at all gets on projection (from PSR-4). */
    public function autoNamespace(string $cid): ?string
    {
        $ctr = $this->containers[$cid] ?? null;
        if ($ctr === null || ($ctr['external_imports'] ?? []) !== []) {
            return null;
        }
        $path = (string) $ctr['path_meta'];
        return Composer::namespaceForPath($this->psr4For($path), $path);
    }

    /**
     * Composer package root (`packages/billing/`, '' for the repo root) a repo-relative path
     * belongs to: the nearest ancestor directory holding a `composer.json` (`Composer::packageRoot`),
     * read from disk because snapshots carry PHP containers only. Every file is in package ''
     * when there is no repo root or no `composer.json` up its chain: nothing to scope by.
     *
     * Framework-neutral: Laravel apps (`apps/api/composer.json`), Symfony bundles, Drupal modules
     * and plain Composer workspaces are all packages the same way.
     */
    public function packageOf(string $path): string
    {
        $dir = dirname($path);
        $dir = $dir === '.' || $dir === '/' ? '' : $dir;
        return $this->packageOfDir[$dir] ??= Composer::packageRoot($this->repoRoot, $path) ?? '';
    }

    /**
     * Key of the package scope `$path` belongs to, unique across repo roots (the package's
     * absolute directory): what process-wide caches such as `learnedClass` are partitioned by.
     */
    public function scopeRoot(string $path): string
    {
        return rtrim((string) $this->repoRoot, '/') . '/' . rtrim($this->packageOf($path), '/');
    }

    /** Repo-relative path of the container that holds symbol `$sid`: the lookup scope of its references. */
    public function scopeOf(string $sid): ?string
    {
        $path = $this->containers[(string) ($this->symbols[$sid]['container_id'] ?? '')]['path_meta'] ?? null;
        return $path === null ? null : (string) $path;
    }

    /**
     * PSR-4 map that applies to a repo-relative path (null: the repo root's): its package's own
     * `composer.json` (directories made repo-relative) ahead of the repo root's, or just the root's.
     *
     * @return array<string, list<string>>
     */
    public function psr4For(?string $path): array
    {
        $pkg = $path === null ? '' : $this->packageOf($path);
        if ($pkg === '' || $this->repoRoot === null || $this->repoRoot === '') {
            return $this->psr4;
        }
        if (!isset($this->packagePsr4[$pkg])) {
            $own = [];
            foreach (Composer::psr4(rtrim($this->repoRoot, '/') . '/' . rtrim($pkg, '/')) as $prefix => $dirs) {
                $own[$prefix] = array_map(static fn ($d) => $d === '' ? rtrim($pkg, '/') : $pkg . $d, $dirs);
            }
            $map = $own + $this->psr4;
            uksort($map, static fn ($a, $b) => strlen((string) $b) <=> strlen((string) $a) ?: strcmp((string) $a, (string) $b));
            $this->packagePsr4[$pkg] = $map;
        }
        return $this->packagePsr4[$pkg];
    }

    /**
     * Pick among symbols declaring the same name (symbol id => container path) for a reference
     * made from repo-relative path `$scope`: the copy in the same Composer package wins, then the
     * repo root package's (a shared one). Null when unscoped, unambiguous or neither exists (the
     * caller's default, the first declarer, applies).
     *
     * @param array<string, string> $alts
     */
    private function pickScoped(array $alts, ?string $scope): ?string
    {
        if ($scope === null || count($alts) < 2) {
            return null;
        }
        $mine = $this->packageOf($scope);
        $shared = null;
        foreach ($alts as $sid => $path) {
            $pkg = $this->packageOf($path);
            if ($pkg === $mine) {
                return (string) $sid;
            }
            if ($pkg === '') {
                $shared ??= (string) $sid;
            }
        }
        return $shared;
    }

    /** The PHP namespace declared by a container's header (or implied by PSR-4 when it has none). */
    public function namespaceOf(string $cid): string
    {
        foreach ($this->containers[$cid]['external_imports'] ?? [] as $entry) {
            if (preg_match('/^\s*namespace\s+([A-Za-z_\x80-\xff][A-Za-z0-9_\x80-\xff\\\\]*)\s*;/mi', (string) $entry, $m)) {
                return $m[1];
            }
        }
        return $this->autoNamespace($cid) ?? '';
    }

    /** @return array{text: string, maps: list<array>, ranges: array<string, array{0:int,1:int}>, header_end: int} */
    public function project(string $cid): array
    {
        if (isset($this->projections[$cid])) {
            return $this->projections[$cid];
        }
        $ctr = $this->containers[$cid] ?? null;
        if ($ctr === null) {
            throw new \RuntimeException("container not found: {$cid}");
        }
        $members = array_map(static fn ($sv) => [
            'symbol_id' => (string) $sv['symbol_id'], 'body' => (string) $sv['body'], 'kind' => (string) $sv['kind'],
        ], $this->members($cid));
        return $this->projections[$cid] = Layout::join(
            array_values(array_map('strval', $ctr['external_imports'] ?? [])),
            $members,
            $this->autoNamespace($cid),
        );
    }

    /**
     * Name-resolved statements of every member of `$cid`.
     *
     * Parses the projected file once. When that fails (some member does not parse), each member
     * is parsed on its own after the container's header, so one broken body never hides the
     * edges or diagnostics of its neighbours.
     *
     * A method symbol gets its `Stmt\ClassMethod` as `nodes` and the assembled class as `host`.
     * A class shell gets a copy of its class node without the split methods as `nodes`, and the
     * assembled class (all methods) as `full`.
     *
     * @return array{file_error: ?\PhpParser\Error, by_symbol: array<string, array{nodes: list<Node>, text: string, base: int, error: ?\PhpParser\Error, lines: LineIndex, host?: Stmt\ClassLike, full?: list<Node>}>}
     */
    public function parsed(string $cid): array
    {
        if (isset($this->parsed[$cid])) {
            return $this->parsed[$cid];
        }
        $proj = $this->project($cid);
        $file = Parsing::parseResolved($proj['text']);
        $out = ['file_error' => $file['error'], 'by_symbol' => []];
        if ($file['error'] === null) {
            $lines = new LineIndex($proj['text']);
            $flat = Parsing::flatten($file['stmts']);
            foreach ($proj['ranges'] as $sid => [$start, $end]) {
                if (isset($proj['hosts'][$sid])) {
                    continue;
                }
                $nodes = [];
                foreach ($flat as $n) {
                    $pos = $n->getStartFilePos();
                    if ($pos >= $start && $pos < max($end, $start + 1)) {
                        $nodes[] = $n;
                    }
                }
                // An opaque `file` member owns the whole file, including braced namespaces.
                if ($this->kindOf((string) $sid) === 'file') {
                    $nodes = $file['stmts'];
                }
                $out['by_symbol'][$sid] = ['nodes' => $nodes, 'text' => $proj['text'], 'base' => $start, 'error' => null, 'lines' => $lines];
            }
            foreach ($proj['children'] as $hostSid => $kids) {
                $entry = $out['by_symbol'][$hostSid] ?? null;
                $class = null;
                foreach ($entry['nodes'] ?? [] as $n) {
                    if ($n instanceof Stmt\ClassLike) {
                        $class = $n;
                        break;
                    }
                }
                $claimed = [];
                foreach ($kids as $kid) {
                    [$start, $end] = $proj['ranges'][$kid];
                    $nodes = [];
                    foreach ($class?->stmts ?? [] as $k => $st) {
                        $pos = $st->getStartFilePos();
                        if ($pos >= $start && $pos < max($end, $start + 1)) {
                            $nodes[] = $st;
                            $claimed[$k] = true;
                        }
                    }
                    $out['by_symbol'][$kid] = ['nodes' => $nodes, 'text' => $proj['text'], 'base' => $start, 'error' => null, 'lines' => $lines] + ($class !== null ? ['host' => $class] : []);
                }
                if ($class !== null) {
                    $shell = clone $class;
                    $shell->stmts = array_values(array_filter($class->stmts, static fn ($k) => !isset($claimed[$k]), ARRAY_FILTER_USE_KEY));
                    $out['by_symbol'][$hostSid]['nodes'] = array_map(static fn ($n) => $n === $class ? $shell : $n, $entry['nodes']);
                    $out['by_symbol'][$hostSid]['full'] = $entry['nodes'];
                }
            }
        } else {
            $header = substr($proj['text'], 0, $proj['header_end']);
            $hosts = [];
            $methods = [];
            foreach ($proj['ranges'] as $sid => [$start, $end]) {
                $sid = (string) $sid;
                $kind = $this->kindOf($sid);
                $body = (string) ($this->symbols[$sid]['body'] ?? substr($proj['text'], $start, $end - $start));
                if ($kind === 'method') {
                    $methods[$sid] = $body;
                    continue;
                }
                $text = $kind === 'file' ? $body : $header . $body;
                $base = $kind === 'file' ? 0 : strlen($header);
                $one = Parsing::parseResolved($text);
                $nodes = [];
                if ($one['error'] === null) {
                    $nodes = $kind === 'file' ? $one['stmts'] : array_values(array_filter(
                        Parsing::flatten($one['stmts']),
                        static fn ($n) => $n->getStartFilePos() >= $base,
                    ));
                    foreach ($nodes as $n) {
                        if ($n instanceof Stmt\ClassLike) {
                            $hosts[$sid] = $n;
                            break;
                        }
                    }
                }
                $out['by_symbol'][$sid] = ['nodes' => $nodes, 'text' => $text, 'base' => $base, 'error' => $one['error'], 'lines' => new LineIndex($text)];
            }
            [$pre, $post] = Layout::methodWrap();
            foreach ($methods as $sid => $body) {
                $hdr = $header === '' ? "<?php\n" : $header;
                $one = Layout::parseMethod($body, $hdr);
                $text = $hdr . $pre . $body . $post;
                $entry = ['nodes' => $one['method'] !== null ? [$one['method']] : [], 'text' => $text, 'base' => strlen($hdr . $pre), 'error' => $one['error'], 'lines' => new LineIndex($text)];
                $hostSid = $proj['hosts'][$sid] ?? null;
                if ($hostSid !== null && isset($hosts[$hostSid])) {
                    $entry['host'] = $hosts[$hostSid];
                }
                if ($one['error'] === null && $one['method'] === null) {
                    $entry['error'] = new \PhpParser\Error('method symbol body must declare exactly one method', ['startLine' => 1]);
                }
                $out['by_symbol'][$sid] = $entry;
            }
        }
        return $this->parsed[$cid] = $out;
    }

    /** Drop cached projections and ASTs (indexes and ClassInfo stay). */
    public function evictParsed(): void
    {
        $this->parsed = [];
        $this->projections = [];
    }

    /** The class shell a method symbol is projected into (null for anything else). */
    public function hostOf(string $sid): ?string
    {
        if ($this->kindOf($sid) !== 'method') {
            return null;
        }
        $cid = (string) ($this->symbols[$sid]['container_id'] ?? '');
        if (!isset($this->containers[$cid])) {
            return null;
        }
        return $this->project($cid)['hosts'][$sid] ?? null;
    }

    /** CodeWalker facts of one symbol (a method is walked inside its class, classes typed from its package). */
    public function walker(string $sid): ?CodeWalker
    {
        $ast = $this->symbolAst($sid);
        if ($ast === null || $ast['error'] !== null) {
            return null;
        }
        $scope = $this->scopeOf($sid);
        $info = fn (string $fqcn) => $this->classInfo($fqcn, $scope);
        if (isset($ast['host'])) {
            return CodeWalker::runInClass($ast['host'], $ast['nodes'], $info);
        }
        return CodeWalker::run($ast['nodes'], $info);
    }

    public function kindOf(string $sid): string
    {
        return (string) ($this->symbols[$sid]['kind'] ?? '');
    }

    /** @return ?array{nodes: list<Node>, text: string, base: int, error: ?\PhpParser\Error, lines: LineIndex} */
    public function symbolAst(string $sid): ?array
    {
        $cid = (string) ($this->symbols[$sid]['container_id'] ?? '');
        if (!isset($this->containers[$cid]) || !($this->symbols[$sid]['alive'] ?? false)) {
            return null;
        }
        return $this->parsed($cid)['by_symbol'][$sid] ?? null;
    }

    /** 1-based line within the symbol body of byte offset `$pos` of its parsed text. */
    public static function bodyLine(array $ast, int $pos): int
    {
        return max(1, $ast['lines']->lineOf(max(0, $pos)) - $ast['lines']->lineOf($ast['base']) + 1);
    }

    /**
     * @return array{classes: array<string, string>, functions: array<string, string>, constants: array<string, string>, methods: array<string, string>, names: array<string, string>}
     *   lower-case FQCN / function FQN / `fqcn::method` => symbol id, constant FQN => symbol id,
     *   symbol id => FQN (`App\X::m` for methods)
     */
    public function index(): array
    {
        if ($this->index !== null) {
            return $this->index;
        }
        $idx = ['classes' => [], 'functions' => [], 'constants' => [], 'methods' => [], 'names' => [], 'alts' => array_fill_keys(self::KINDS, [])];
        foreach ($this->containers as $cid => $ctr) {
            $cid = (string) $cid;
            if (!$this->isPhp($cid)) {
                continue;
            }
            $ns = null;
            $hostFq = null; // class shell the following methods are projected into
            foreach ($this->members($cid) as $sv) {
                $sid = (string) $sv['symbol_id'];
                $kind = (string) $sv['kind'];
                if ($kind === 'method') {
                    $ns ??= $this->namespaceOf($cid);
                    $display = (string) $sv['display_name'];
                    $classFq = $hostFq;
                    if ($classFq === null && ($cut = strrpos(Model::baseName($display), '::')) !== false) {
                        // A method that arrived without its shell (projection slice): its
                        // display name still names the class.
                        $classFq = ($ns === '' ? '' : $ns . '\\') . substr($display, 0, $cut);
                    }
                    if ($classFq !== null) {
                        $fq = $classFq . '::' . Model::methodName($display);
                        $this->indexName($idx, 'methods', strtolower($fq), $sid);
                        $idx['names'][$sid] = $fq;
                        $hash = (string) ($sv['body_hash'] ?? '');
                        if (count(self::$bodyHosts) > 500000) {
                            self::$bodyHosts = []; // long session: start over rather than grow without bound
                        }
                        self::$bodyHosts[$hash !== '' ? $hash : Model::sha256('body:' . Model::LANGUAGE . "\0" . $sv['body'])] = ['fqcn' => $classFq, 'scope' => $this->scopeRoot((string) $this->containers[$cid]['path_meta'])];
                    }
                    continue;
                }
                $hostFq = null;
                if ($kind === 'file') {
                    $this->indexOpaque($cid, $sid, $idx);
                    continue;
                }
                // Conditional declarations (`if (..) { class X {} }`) and `class_alias()` inside statements.
                if (in_array($kind, ['statement', 'return', 'anonymous_class'], true)
                    && preg_match('/\b(class|interface|trait|enum|class_alias)\b/i', (string) $sv['body'])) {
                    $this->indexOpaque($cid, $sid, $idx);
                }
                $ns ??= $this->namespaceOf($cid);
                $name = Model::baseName((string) $sv['display_name']);
                $fq = ($ns === '' ? '' : $ns . '\\') . $name;
                if (in_array($kind, ['class', 'interface', 'trait', 'enum'], true)) {
                    $this->indexName($idx, 'classes', strtolower($fq), $sid);
                    $idx['names'][$sid] = $fq;
                    $hostFq = $fq;
                } elseif ($kind === 'function') {
                    $this->indexName($idx, 'functions', strtolower($fq), $sid);
                    $idx['names'][$sid] = $fq;
                } elseif ($kind === 'constant') {
                    // `define('X', ..)` is always global; `const X` is namespaced.
                    $isDefine = str_starts_with(ltrim(self::stripLeadingComments((string) $sv['body'])), 'define');
                    $cfq = $isDefine ? $name : $fq;
                    $this->indexName($idx, 'constants', $cfq, $sid);
                    $idx['names'][$sid] = $cfq;
                }
            }
        }
        $this->index = $idx;
        $this->learn($idx);
        return $idx;
    }

    /**
     * First declarer of `$name` wins the plain index; every declarer of a name declared more
     * than once (two Composer packages each declaring `helper()` or `App\X`) is kept in `alts`
     * (symbol id => container path) for `pickScoped`, so none of them is dropped.
     */
    private function indexName(array &$idx, string $kind, string $name, string $sid): void
    {
        $first = $idx[$kind][$name] ??= $sid;
        if ($first !== $sid) {
            $idx['alts'][$kind][$name][$first] ??= $this->pathOfSymbol($first);
            $idx['alts'][$kind][$name][$sid] = $this->pathOfSymbol($sid);
        }
    }

    private function learn(array $idx): void
    {
        $key = (string) $this->repoRoot;
        $known = self::$known[$key] ?? ['classes' => [], 'functions' => [], 'constants' => [], 'methods' => [], 'alts' => array_fill_keys(self::KINDS, [])];
        foreach (self::KINDS as $kind) {
            foreach ($idx[$kind] as $name => $sid) {
                $known[$kind][$name] = $sid;
            }
        }
        // Declarers inside nested packages (and, once a name has those, in the root package) by
        // package: one per package, the latest seen replacing an earlier one (a moved or
        // re-created declaration).
        foreach (self::KINDS as $kind) {
            foreach ($idx[$kind] as $name => $first) {
                foreach ($idx['alts'][$kind][$name] ?? [$first => $this->pathOfSymbol($first)] as $sid => $path) {
                    $pkg = $this->packageOf($path);
                    if ($pkg === '' && !isset($known['alts'][$kind][$name])) {
                        continue;
                    }
                    foreach ($known['alts'][$kind][$name] ?? [] as $other => $otherPath) {
                        if ((string) $other !== (string) $sid && $this->packageOf($otherPath) === $pkg) {
                            unset($known['alts'][$kind][$name][$other]);
                        }
                    }
                    $known['alts'][$kind][$name][(string) $sid] = $path;
                }
            }
        }
        // Forget names whose symbol this snapshot shows deleted.
        foreach ($this->symbols as $sid => $sv) {
            if (!($sv['alive'] ?? true)) {
                $sid = (string) $sid;
                foreach (self::KINDS as $kind) {
                    foreach (array_keys($known[$kind] ?? [], $sid, true) as $name) {
                        unset($known[$kind][$name]);
                    }
                }
                foreach (self::KINDS as $kind) {
                    foreach ($known['alts'][$kind] as $name => $alts) {
                        if (!isset($alts[$sid])) {
                            continue;
                        }
                        unset($alts[$sid]);
                        if ($alts === []) {
                            unset($known['alts'][$kind][$name]);
                            continue;
                        }
                        $known['alts'][$kind][$name] = $alts;
                        // Another package's copy of the name stays reachable.
                        $known[$kind][$name] ??= (string) array_key_first($alts);
                    }
                }
            }
        }
        self::$known[$key] = $known;
        if ($this->repoRoot !== null && $this->repoRoot === Server::repoRoot()) {
            // Persist only for the session's repo (not the temp roots of `import_files`).
            KnownNames::remember($this->repoRoot, array_keys($idx['classes']), array_keys($idx['functions']));
        }
    }

    private function pathOfSymbol(string $sid): string
    {
        return (string) ($this->containers[(string) ($this->symbols[$sid]['container_id'] ?? '')]['path_meta'] ?? '');
    }

    /**
     * Symbol of this snapshot declaring `$name` (an index key: lower-case FQCN / function FQN /
     * `fqcn::method`, or a constant FQN) of `$kind`, seen from repo-relative path `$scope`
     * (null: unscoped, the first declarer).
     */
    public function indexedSymbol(string $kind, string $name, ?string $scope): ?string
    {
        $idx = $this->index();
        return $this->pickScoped($idx['alts'][$kind][$name] ?? [], $scope) ?? ($idx[$kind][$name] ?? null);
    }

    /**
     * Learned (out-of-slice) symbol declaring `$name` of `$kind`, scoped like `indexedSymbol`.
     * Off for full imports (`complete`), which see every declaration.
     */
    public function knownSymbol(string $kind, string $name, ?string $scope): ?string
    {
        $known = self::$known[(string) $this->repoRoot] ?? null;
        if ($known === null || $this->complete) {
            return null;
        }
        return $this->pickScoped($known['alts'][$kind][$name] ?? [], $scope) ?? ($known[$kind][$name] ?? null);
    }

    /**
     * Edge target for a class name referenced from `$scope`: this snapshot first, then the exact
     * id this process learned from an earlier snapshot of the repo. Never a guessed id: a resolved
     * edge to a symbol the store does not have would fail the engine's dangling-reference check
     * on a valid commit.
     */
    public function classTarget(string $fqcn, ?string $scope): ?string
    {
        return $this->classSymbol($fqcn, $scope) ?? $this->knownSymbol('classes', strtolower(ltrim($fqcn, '\\')), $scope);
    }

    private function indexOpaque(string $cid, string $sid, array &$idx): void
    {
        $ast = $this->parsed($cid)['by_symbol'][$sid] ?? null;
        if ($ast === null) {
            return;
        }
        $finder = new \PhpParser\NodeFinder();
        foreach ($finder->findInstanceOf($ast['nodes'], Stmt\ClassLike::class) as $cl) {
            if (isset($cl->namespacedName)) {
                $this->indexName($idx, 'classes', strtolower($cl->namespacedName->toString()), $sid);
            }
        }
        foreach ($finder->findInstanceOf($ast['nodes'], Stmt\Function_::class) as $fn) {
            if (isset($fn->namespacedName)) {
                $this->indexName($idx, 'functions', strtolower($fn->namespacedName->toString()), $sid);
            }
        }
        foreach ($finder->findInstanceOf($ast['nodes'], \PhpParser\Node\Expr\FuncCall::class) as $call) {
            if ($call->name instanceof \PhpParser\Node\Name && $call->name->toLowerString() === 'class_alias'
                && isset($call->args[1]) && $call->args[1] instanceof \PhpParser\Node\Arg
                && $call->args[1]->value instanceof \PhpParser\Node\Scalar\String_) {
                $this->aliases[strtolower(ltrim($call->args[1]->value->value, '\\'))] = true;
            }
        }
    }

    public static function stripLeadingComments(string $text): string
    {
        $t = ltrim($text);
        while (str_starts_with($t, '//') || str_starts_with($t, '/*') || (str_starts_with($t, '#') && !str_starts_with($t, '#['))) {
            if (str_starts_with($t, '/*')) {
                $close = strpos($t, '*/');
                $t = $close === false ? '' : ltrim(substr($t, $close + 2));
            } else {
                $nl = strpos($t, "\n");
                $t = $nl === false ? '' : ltrim(substr($t, $nl + 1));
            }
        }
        return $t;
    }

    /** Snapshot symbol declaring class-like `$fqcn`, seen from repo-relative path `$scope`. */
    public function classSymbol(string $fqcn, ?string $scope): ?string
    {
        return $this->indexedSymbol('classes', strtolower(ltrim($fqcn, '\\')), $scope);
    }

    /** ClassInfo for a project class-like present in this snapshot, seen from `$scope` (null when unknown). */
    public function classInfo(string $fqcn, ?string $scope): ?ClassInfo
    {
        $key = strtolower(ltrim($fqcn, '\\'));
        $sid = $this->classSymbol($fqcn, $scope);
        // Keyed by the declaring symbol too: sibling packages can declare the same FQCN.
        $memo = $key . "\0" . ($sid ?? '');
        if (array_key_exists($memo, $this->classInfos)) {
            return $this->classInfos[$memo];
        }
        $this->classInfos[$memo] = null;
        if ($sid === null) {
            return null;
        }
        $ast = $this->symbolAst($sid);
        if ($ast === null) {
            return null;
        }
        $finder = new \PhpParser\NodeFinder();
        foreach ($finder->findInstanceOf($ast['full'] ?? $ast['nodes'], Stmt\ClassLike::class) as $cl) {
            if (isset($cl->namespacedName) && strtolower($cl->namespacedName->toString()) === $key) {
                $info = ClassInfo::fromNode($cl, $cl->namespacedName->toString());
                self::$learnedClasses[$this->scopeRoot($this->pathOfSymbol($sid))][$key] = $info;
                return $this->classInfos[$memo] = $info;
            }
        }
        return null;
    }

    /**
     * Class of a method body seen in any snapshot (by body hash) and the package scope
     * (`scopeRoot`) declaring it, or null.
     *
     * @return ?array{fqcn: string, scope: string}
     */
    public static function learnedHost(string $body): ?array
    {
        return self::$bodyHosts[Model::sha256('body:' . Model::LANGUAGE . "\0" . $body)] ?? null;
    }

    /**
     * Last ClassInfo this process built for `$fqcn` (for rename, which gets no snapshot): the one
     * declared in package scope `$scope` (a `scopeRoot`), else the only one learned for that name.
     * A name several packages declare is never answered with another package's class: null.
     */
    public static function learnedClass(string $fqcn, ?string $scope): ?ClassInfo
    {
        $key = strtolower(ltrim($fqcn, '\\'));
        if ($scope !== null && isset(self::$learnedClasses[$scope][$key])) {
            return self::$learnedClasses[$scope][$key];
        }
        $found = null;
        foreach (self::$learnedClasses as $classes) {
            if (isset($classes[$key])) {
                if ($found !== null) {
                    return null;
                }
                $found = $classes[$key];
            }
        }
        return $found;
    }

    /**
     * The method symbol `$fqcn->$method()` runs: the first class in the hierarchy (own class,
     * traits, parent, interfaces) that declares it, if that declaration is a method symbol.
     * Out-of-snapshot classes fall back to the exact id learned from an earlier snapshot.
     */
    public function methodTarget(string $fqcn, string $method, ?string $scope): ?string
    {
        $lower = strtolower($method);
        $queue = [ltrim($fqcn, '\\')];
        $seen = [];
        while ($queue !== []) {
            $cls = array_shift($queue);
            $key = strtolower($cls);
            if (isset($seen[$key])) {
                continue;
            }
            $seen[$key] = true;
            $sid = $this->indexedSymbol('methods', $key . '::' . $lower, $scope);
            if ($sid !== null) {
                return $sid;
            }
            $info = $this->classInfo($cls, $scope);
            if ($info === null) {
                if ($this->classSymbol($cls, $scope) === null) {
                    $known = $this->knownSymbol('methods', $key . '::' . $lower, $scope);
                    if ($known !== null) {
                        return $known;
                    }
                }
                continue;
            }
            if (isset($info->methods[$lower])) {
                return null; // declared inside an unsplit class body
            }
            array_push($queue, ...$info->traits);
            if ($info->parent !== null) {
                $queue[] = $info->parent;
            }
            array_push($queue, ...$info->interfaces);
        }
        return null;
    }

    /**
     * The symbol that declares property `$prop` of `$fqcn`: the constructor method for a promoted
     * parameter, else the class (shell). Methods calling through `$this->prop` depend on it.
     */
    public function propertyOwnerSymbol(string $fqcn, string $prop, ?string $scope): ?string
    {
        $info = $this->classInfo($fqcn, $scope);
        if ($info !== null && isset($info->promoted[$prop])) {
            return $this->methodTarget($fqcn, '__construct', $scope) ?? $this->classTarget($fqcn, $scope);
        }
        return $this->classTarget($fqcn, $scope);
    }

    /** The `Stmt\Function_` declaring project function `$sid` (guarded helpers included). */
    public function functionNode(string $sid): ?Stmt\Function_
    {
        $ast = $this->symbolAst($sid);
        if ($ast === null) {
            return null;
        }
        foreach ($ast['nodes'] as $n) {
            if ($n instanceof Stmt\Function_) {
                return $n;
            }
            if ($n instanceof Stmt\If_ && ($g = Layout::guardedFunction($n)) !== null) {
                return $g;
            }
        }
        return null;
    }
}
