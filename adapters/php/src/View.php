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
    /** @var array<string, ?ClassInfo> */
    private array $classInfos = [];
    /** @var array<string, true> lower-case class names created with `class_alias()` */
    public array $aliases = [];

    /**
     * Process-wide name => symbol id knowledge per repo root, learned from every import and
     * snapshot this sidecar saw. SACE hands adapters closure slices, so a body that starts
     * using a class outside the slice still gets its edge (and thus `callers` / `rename_symbol`
     * coverage) from here.
     *
     * @var array<string, array{classes: array<string, string>, functions: array<string, string>, constants: array<string, string>, methods: array<string, string>}>
     */
    private static array $known = [];

    /**
     * Method body hash => FQCN of the class it belongs to, for every method symbol this process
     * has seen. `rename_symbol_body` gets a bare body, and needs its class to type `$this`.
     *
     * @var array<string, string>
     */
    private static array $bodyHosts = [];

    /** @var array<string, ClassInfo> lower-case FQCN => last ClassInfo built for it */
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
        return Composer::namespaceForPath($this->psr4, (string) $ctr['path_meta']);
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

    /** CodeWalker facts of one symbol (a method is walked inside its class). */
    public function walker(string $sid): ?CodeWalker
    {
        $ast = $this->symbolAst($sid);
        if ($ast === null || $ast['error'] !== null) {
            return null;
        }
        $info = fn (string $fqcn) => $this->classInfo($fqcn);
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
        $idx = ['classes' => [], 'functions' => [], 'constants' => [], 'methods' => [], 'names' => []];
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
                        $idx['methods'][strtolower($fq)] ??= $sid;
                        $idx['names'][$sid] = $fq;
                        $hash = (string) ($sv['body_hash'] ?? '');
                        if (count(self::$bodyHosts) > 500000) {
                            self::$bodyHosts = []; // long session: start over rather than grow without bound
                        }
                        self::$bodyHosts[$hash !== '' ? $hash : Model::sha256('body:' . Model::LANGUAGE . "\0" . $sv['body'])] = $classFq;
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
                    $idx['classes'][strtolower($fq)] ??= $sid;
                    $idx['names'][$sid] = $fq;
                    $hostFq = $fq;
                } elseif ($kind === 'function') {
                    $idx['functions'][strtolower($fq)] ??= $sid;
                    $idx['names'][$sid] = $fq;
                } elseif ($kind === 'constant') {
                    // `define('X', ..)` is always global; `const X` is namespaced.
                    $isDefine = str_starts_with(ltrim(self::stripLeadingComments((string) $sv['body'])), 'define');
                    $cfq = $isDefine ? $name : $fq;
                    $idx['constants'][$cfq] ??= $sid;
                    $idx['names'][$sid] = $cfq;
                }
            }
        }
        $this->index = $idx;
        $this->learn($idx);
        return $idx;
    }

    private function learn(array $idx): void
    {
        $key = (string) $this->repoRoot;
        $known = self::$known[$key] ?? ['classes' => [], 'functions' => [], 'constants' => [], 'methods' => []];
        foreach (['classes', 'functions', 'constants', 'methods'] as $kind) {
            foreach ($idx[$kind] as $name => $sid) {
                $known[$kind][$name] = $sid;
            }
        }
        // Forget names whose symbol this snapshot shows deleted.
        foreach ($this->symbols as $sid => $sv) {
            if (!($sv['alive'] ?? true)) {
                foreach (['classes', 'functions', 'constants', 'methods'] as $kind) {
                    foreach (array_keys($known[$kind] ?? [], (string) $sid, true) as $name) {
                        unset($known[$kind][$name]);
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

    /**
     * Edge target for a class name: this snapshot first, then the exact id this process learned
     * from an earlier snapshot of the repo. Never a guessed id: a resolved edge to a symbol the
     * store does not have would fail the engine's dangling-reference check on a valid commit.
     */
    public function classTarget(string $fqcn): ?string
    {
        $local = $this->classSymbol($fqcn);
        if ($local !== null || $this->complete) {
            return $local;
        }
        return self::$known[(string) $this->repoRoot]['classes'][strtolower(ltrim($fqcn, '\\'))] ?? null;
    }

    /** Learned (out-of-slice) symbol for a function / constant name. */
    public function knownSymbol(string $kind, string $name): ?string
    {
        if ($this->complete) {
            return null;
        }
        return self::$known[(string) $this->repoRoot][$kind][$name] ?? null;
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
                $idx['classes'][strtolower($cl->namespacedName->toString())] ??= $sid;
            }
        }
        foreach ($finder->findInstanceOf($ast['nodes'], Stmt\Function_::class) as $fn) {
            if (isset($fn->namespacedName)) {
                $idx['functions'][strtolower($fn->namespacedName->toString())] ??= $sid;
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

    public function classSymbol(string $fqcn): ?string
    {
        return $this->index()['classes'][strtolower(ltrim($fqcn, '\\'))] ?? null;
    }

    /** ClassInfo for a project class-like present in this snapshot (null when unknown). */
    public function classInfo(string $fqcn): ?ClassInfo
    {
        $key = strtolower(ltrim($fqcn, '\\'));
        if (array_key_exists($key, $this->classInfos)) {
            return $this->classInfos[$key];
        }
        $this->classInfos[$key] = null;
        $sid = $this->classSymbol($fqcn);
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
                self::$learnedClasses[$key] = $info;
                return $this->classInfos[$key] = $info;
            }
        }
        return null;
    }

    /** Class of a method body seen in any snapshot (by body hash), or null. */
    public static function learnedHost(string $body): ?string
    {
        return self::$bodyHosts[Model::sha256('body:' . Model::LANGUAGE . "\0" . $body)] ?? null;
    }

    /** Last ClassInfo this process built for `$fqcn` (for rename, which gets no snapshot). */
    public static function learnedClass(string $fqcn): ?ClassInfo
    {
        return self::$learnedClasses[strtolower(ltrim($fqcn, '\\'))] ?? null;
    }

    /**
     * The method symbol `$fqcn->$method()` runs: the first class in the hierarchy (own class,
     * traits, parent, interfaces) that declares it, if that declaration is a method symbol.
     * Out-of-snapshot classes fall back to the exact id learned from an earlier snapshot.
     */
    public function methodTarget(string $fqcn, string $method): ?string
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
            $sid = $this->index()['methods'][$key . '::' . $lower] ?? null;
            if ($sid !== null) {
                return $sid;
            }
            $info = $this->classInfo($cls);
            if ($info === null) {
                if ($this->classSymbol($cls) === null && !$this->complete) {
                    $known = self::$known[(string) $this->repoRoot]['methods'][$key . '::' . $lower] ?? null;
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
    public function propertyOwnerSymbol(string $fqcn, string $prop): ?string
    {
        $info = $this->classInfo($fqcn);
        if ($info !== null && isset($info->promoted[$prop])) {
            return $this->methodTarget($fqcn, '__construct') ?? $this->classTarget($fqcn);
        }
        return $this->classTarget($fqcn);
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
