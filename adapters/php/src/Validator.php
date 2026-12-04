<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

use PhpParser\Node;

/**
 * `validate_scoped`: checks only the `to_check` symbols and reports `{symbol_id, line, message,
 * suggestion}` with `line` counted from the start of the symbol body.
 *
 * Tier 1 (always on, static, never runs project code):
 *  1. every checked body parses (`nikic/php-parser`), and so does the projected file;
 *  2. `php -l` accepts the projected file (compile-time errors such as duplicate methods);
 *  3. the body still declares the symbol's name and its recorded contract matches the body;
 *  4. no duplicate class-like / function declarations;
 *  5. names inside the project's own PSR-4 namespaces resolve (classes, qualified functions);
 *  6. calls to project methods / functions / constructors exist and pass enough arguments, and
 *     class constants / enum cases exist, but only when the target's whole hierarchy is project
 *     code with no `__call` / `__callStatic` / `@method` / `@mixin`. Anything extending a vendor
 *     class (Eloquent `Model`, `Facade`, `FormRequest`, `Request`, `JsonResource`, ...) is skipped.
 * Tier 2: PHPStan / Larastan when the repo has `vendor/bin/phpstan` and a config (see Phpstan).
 */
final class Validator
{
    public static bool $lastPhpstan = false;

    /** Laravel global helpers: a project helper of the same name is never arity-checked. */
    public const LARAVEL_HELPERS = [
        'abort', 'abort_if', 'abort_unless', 'action', 'app', 'app_path', 'asset', 'auth', 'back', 'base_path',
        'bcrypt', 'blank', 'broadcast', 'cache', 'class_basename', 'collect', 'config', 'config_path', 'context',
        'cookie', 'csrf_field', 'csrf_token', 'data_fill', 'data_get', 'data_set', 'database_path', 'dd', 'decrypt',
        'defer', 'dispatch', 'dispatch_sync', 'dump', 'encrypt', 'env', 'event', 'fake', 'filled', 'info', 'lang_path',
        'logger', 'logs', 'method_field', 'mix', 'now', 'old', 'once', 'optional', 'policy', 'public_path', 'redirect',
        'report', 'report_if', 'report_unless', 'request', 'rescue', 'resolve', 'resource_path', 'response', 'retry',
        'route', 'secure_asset', 'secure_url', 'session', 'storage_path', 'str', 'tap', 'throw_if', 'throw_unless',
        'to_route', 'today', 'trans', 'trans_choice', 'url', 'validator', 'value', 'view', 'when', 'with', '__',
    ];

    /** @var array<string, true> lower-case FQCNs seen in any snapshot this process handled */
    public static array $seenClasses = [];

    /** @var list<array> */
    private array $diags = [];
    /** @var array<string, true> lower-case method names probed with `method_exists` / `is_callable` in the current symbol */
    private array $guarded = [];
    /** @var array<string, list<string>> lower FQN => symbol ids declaring it */
    private array $declared = [];

    public function __construct(private readonly View $view)
    {
    }

    private function diag(string $sid, int $line, string $message, ?string $suggestion = null): void
    {
        $this->diags[] = ['symbol_id' => $sid, 'line' => max(1, $line), 'message' => $message, 'suggestion' => $suggestion];
    }

    /** @param list<string> $toCheck @return list<array> */
    public function run(array $toCheck): array
    {
        self::$lastPhpstan = false;
        $checked = [];
        $byCtr = [];
        foreach ($toCheck as $sid) {
            $sv = $this->view->symbols[$sid] ?? null;
            if ($sv === null || !($sv['alive'] ?? false) || ($sv['language'] ?? '') !== Model::LANGUAGE) {
                continue;
            }
            $cid = (string) $sv['container_id'];
            if (!isset($this->view->containers[$cid])) {
                continue;
            }
            $checked[$sid] = true;
            $byCtr[$cid][] = $sid;
        }
        if ($checked === []) {
            return [];
        }
        $this->collectDeclarations();
        foreach ($this->view->index()['classes'] as $lower => $_) {
            self::$seenClasses[$lower] = true;
        }

        $syntaxOk = true;
        ksort($byCtr, SORT_STRING);
        // A wide check (a large rename or a whole-repo validation) keeps one container's ASTs at a
        // time; ClassInfo of every class seen stays cached, so cross-container lookups stay cheap.
        $evict = count($byCtr) > 8;
        foreach ($byCtr as $cid => $sids) {
            if ($evict) {
                $this->view->evictParsed();
            }
            $bad = [];
            foreach ($sids as $sid) {
                $before = count($this->diags);
                try {
                    if (!$this->checkSyntax($sid)) {
                        $bad[$sid] = true;
                        continue;
                    }
                    $this->checkSymbol($sid);
                } catch (\Throwable $e) {
                    // Fail open on analyzer bugs: never block a commit because the checker crashed.
                    array_splice($this->diags, $before);
                    Server::log("semantic check crashed on {$sid}: " . $e->getMessage() . "\n" . $e->getTraceAsString());
                }
            }
            if ($bad !== []) {
                $syntaxOk = false;
                continue;
            }
            try {
                if (!$this->checkProjectedFile($cid, $checked)) {
                    $syntaxOk = false;
                }
            } catch (\Throwable $e) {
                Server::log("projected-file check crashed on {$cid}: " . $e->getMessage());
            }
        }
        if ($syntaxOk && $this->diags === []) {
            try {
                foreach (Phpstan::check($this->view, array_keys($byCtr), $checked) as $d) {
                    $this->diags[] = $d;
                }
            } catch (\Throwable $e) {
                Server::log('phpstan tier skipped: ' . $e->getMessage());
            }
        }
        $uniq = [];
        foreach ($this->diags as $d) {
            $uniq[$d['symbol_id'] . "\0" . $d['line'] . "\0" . $d['message']] = $d;
        }
        return array_values($uniq);
    }

    private function collectDeclarations(): void
    {
        $idx = $this->view->index();
        foreach ($this->view->containers as $cid => $_) {
            if (!$this->view->isPhp((string) $cid)) {
                continue;
            }
            $ns = $this->view->namespaceOf((string) $cid);
            foreach ($this->view->members((string) $cid) as $sv) {
                $kind = (string) $sv['kind'];
                $group = in_array($kind, ['class', 'interface', 'trait', 'enum'], true) ? 'class' : ($kind === 'function' ? 'function' : null);
                if ($group === null) {
                    continue;
                }
                $fq = strtolower(($ns === '' ? '' : $ns . '\\') . Model::baseName((string) $sv['display_name']));
                $this->declared[$group . ':' . $fq][] = (string) $sv['symbol_id'];
            }
        }
        unset($idx);
    }

    /** Per-symbol parse after the container header. Returns false (and reports) on a syntax error. */
    private function checkSyntax(string $sid): bool
    {
        $sv = $this->view->symbols[$sid];
        $cid = (string) $sv['container_id'];
        $proj = $this->view->project($cid);
        $isFile = $sv['kind'] === 'file';
        $header = $isFile ? '' : substr($proj['text'], 0, $proj['header_end']);
        if ($header === '' && !$isFile) {
            $header = "<?php\n";
        }
        if ($sv['kind'] === 'method') {
            // A method body only parses inside a class.
            [$pre, $post] = Layout::methodWrap();
            $header .= $pre;
            $text = $header . $sv['body'] . $post;
        } else {
            $text = $header . $sv['body'];
        }
        try {
            Parsing::parser()->parse($text);
        } catch (\PhpParser\Error $e) {
            $headerLines = substr_count($header, "\n");
            $line = $e->getStartLine() > 0 ? $e->getStartLine() - $headerLines : 1;
            $this->diag($sid, $line, 'syntax error: ' . $e->getRawMessage(), 'fix the PHP syntax of this symbol body');
            return false;
        }
        return true;
    }

    /** Whole projected file: parses, and `php -l` compiles it. */
    private function checkProjectedFile(string $cid, array $checked): bool
    {
        $proj = $this->view->project($cid);
        $path = (string) $this->view->containers[$cid]['path_meta'];
        $parsed = $this->view->parsed($cid);
        if ($parsed['file_error'] !== null) {
            $e = $parsed['file_error'];
            $this->reportFileError($cid, $proj, $e->getStartLine(), 'syntax error in projected ' . $path . ': ' . $e->getRawMessage(), $checked);
            return false;
        }
        $lint = Lint::check($path, $proj['text'], $this->view->repoRoot !== null ? $this->view->repoRoot . '/' . $path : null);
        if ($lint !== null) {
            $this->reportFileError($cid, $proj, $lint['line'], $lint['message'], $checked);
            return false;
        }
        return true;
    }

    private function reportFileError(string $cid, array $proj, int $fileLine, string $message, array $checked): void
    {
        $lines = new LineIndex($proj['text']);
        foreach ($proj['maps'] as $entry) {
            $startLine = $lines->lineOf($entry['start_byte']);
            $endLine = $lines->lineOf(max($entry['start_byte'], $entry['end_byte'] - 1));
            if ($fileLine < $startLine || $fileLine > $endLine) {
                continue;
            }
            $sid = $entry['symbol_id'];
            if ($sid === null) {
                break; // header: blame the first checked member below
            }
            if (isset($checked[$sid])) {
                $this->diag($sid, $fileLine - $startLine + 1, $message);
            }
            return;
        }
        foreach ($this->view->members($cid) as $sv) {
            if (isset($checked[$sv['symbol_id']])) {
                $this->diag((string) $sv['symbol_id'], 1, $message . ' (in the container header)', 'check the container\'s external_imports');
                return;
            }
        }
    }

    private function checkSymbol(string $sid): void
    {
        $sv = $this->view->symbols[$sid];
        $scope = $this->view->scopeOf($sid);
        $ast = $this->view->symbolAst($sid);
        if ($ast === null || $ast['error'] !== null) {
            return;
        }
        $this->checkIdentity($sid, $sv, $ast);
        $this->checkDuplicates($sid, $sv);
        $walker = $this->view->walker($sid);
        if ($walker === null) {
            return;
        }
        $this->guarded = self::guardedNames($ast['nodes']);
        foreach ($walker->facts as $f) {
            $line = View::bodyLine($ast, $f['node']->getStartFilePos());
            match ($f['type']) {
                'class_ref' => $f['soft'] ? null : $this->checkClassRef($sid, $line, $f['fqcn']),
                'new' => $this->checkNew($sid, $line, $f),
                'static_call' => $this->checkCall($sid, $line, $f['fqcn'], $f['method'], $f['args'], true, $f),
                'method_call' => $f['uncertain'] ? null : $this->checkCall($sid, $line, $f['fqcn'], $f['method'], $f['args'], false, $f),
                'func_call' => $this->checkFunction($sid, $line, $f),
                'class_const' => $f['late_static'] ? null : $this->checkConst($sid, $line, $f['fqcn'], $f['name']),
                default => null,
            };
        }
        foreach (Analyzer::routes($this->view, $sid) as $route) {
            if ($route['class'] === null || $route['class_method'] === null) {
                continue;
            }
            $line = View::bodyLine($ast, $route['node']->getStartFilePos());
            $class = $route['class'];
            if ($this->view->classSymbol($class, $scope) === null && !str_contains($class, '\\')
                && $this->view->classSymbol('App\\Http\\Controllers\\' . $class, $scope) !== null) {
                $class = 'App\\Http\\Controllers\\' . $class;
            }
            if (!$this->checkClassRef($sid, $line, $class)) {
                continue;
            }
            $res = $this->resolveMethod($class, $route['class_method'], $scope);
            if ($res['status'] === 'missing') {
                $this->diag($sid, $line, sprintf('route %s %s points at %s@%s, which does not exist', $route['method'], $route['uri'], $class, $route['class_method']), $this->didYouMean($route['class_method'], $res['candidates']));
            }
        }
    }

    /** The body still declares the symbol's own name, and the recorded contract matches it. */
    private function checkIdentity(string $sid, array $sv, array $ast): void
    {
        $kind = (string) $sv['kind'];
        if ($kind === 'method') {
            $real = array_values(array_filter($ast['nodes'], static fn ($n) => !$n instanceof Node\Stmt\Nop));
            $want = Model::methodName((string) $sv['display_name']);
            $name = count($real) === 1 && $real[0] instanceof Node\Stmt\ClassMethod ? $real[0]->name->toString() : null;
            if ($name === null || strcasecmp($name, $want) !== 0) {
                $this->diag($sid, 1, sprintf('method symbol `%s` must declare exactly one method `%s`, but its body declares %s', $sv['display_name'], $want, $name === null ? (count($real) === 0 ? 'none' : count($real) . ' members') : "`{$name}`"), 'use rename_symbol to rename a method; use create_symbol to add another method to the class');
                return;
            }
        } elseif (in_array($kind, ['class', 'interface', 'trait', 'enum', 'function', 'constant'], true)) {
            $first = null;
            foreach ($ast['nodes'] as $n) {
                if (!$n instanceof Node\Stmt\Nop) {
                    $first = $n;
                    break;
                }
            }
            [, $name] = $first !== null ? Layout::classify($first) : ['statement', null];
            $want = Model::baseName((string) $sv['display_name']);
            $same = $name !== null && ($kind === 'constant' ? $name === $want : strcasecmp($name, $want) === 0);
            if (!$same) {
                $this->diag($sid, 1, sprintf('symbol `%s` (%s) must declare `%s`, but its body declares %s', $sv['display_name'], $kind, $want, $name === null ? 'no named declaration' : "`{$name}`"), 'use rename_symbol to rename a symbol; keep one declaration per symbol');
                return;
            }
        }
        if (($sv['contract']['language'] ?? Model::LANGUAGE) !== Model::LANGUAGE) {
            return;
        }
        $recorded = self::stripSchema((string) ($sv['contract']['surface'] ?? ''));
        $actual = Analyzer::surface($this->view, $sid);
        if ($recorded !== $actual) {
            $this->diag($sid, 1, 'stale contract: the body declares a different public surface than the recorded contract', 'set contract_surface to: ' . $actual);
        }
    }

    private static function stripSchema(string $surface): string
    {
        $at = strpos($surface, '@sace-contract-schema');
        if ($at === false) {
            return $surface;
        }
        $cut = strrpos(substr($surface, 0, $at), "\n");
        return $cut === false ? '' : substr($surface, 0, $cut);
    }

    private function checkDuplicates(string $sid, array $sv): void
    {
        $kind = (string) $sv['kind'];
        $group = in_array($kind, ['class', 'interface', 'trait', 'enum'], true) ? 'class' : ($kind === 'function' ? 'function' : null);
        if ($group === null) {
            return;
        }
        $ns = $this->view->namespaceOf((string) $sv['container_id']);
        $fq = ($ns === '' ? '' : $ns . '\\') . Model::baseName((string) $sv['display_name']);
        // Each Composer package of a monorepo declares its own names (sibling Laravel apps'
        // `App\...` classes, two packages' `helper()` functions): a duplicate is one in the same package.
        $pkg = $this->view->packageOf((string) $this->view->scopeOf($sid));
        $others = array_values(array_filter($this->declared[$group . ':' . strtolower($fq)] ?? [], fn ($o) => $o !== $sid && $this->view->packageOf((string) $this->view->scopeOf((string) $o)) === $pkg));
        if ($others === []) {
            return;
        }
        // A guarded helper (`if (! function_exists(..))`) may legitimately be declared twice.
        if ($group === 'function' && str_starts_with(ltrim(View::stripLeadingComments((string) $sv['body'])), 'if')) {
            return;
        }
        $where = array_map(fn ($o) => $o . ' in ' . ($this->view->containers[$this->view->symbols[$o]['container_id']]['path_meta'] ?? '?'), $others);
        $this->diag($sid, 1, sprintf('duplicate declaration of %s %s (also declared by %s)', $group, $fq, implode(', ', $where)), 'rename or delete one of the declarations');
    }

    /** Known or external? Reports (and returns false) for an undefined project-namespace class. */
    private function checkClassRef(string $sid, int $line, string $fqcn): bool
    {
        $fqcn = ltrim($fqcn, '\\');
        $scope = $this->view->scopeOf($sid);
        $psr4 = $this->view->psr4For($scope);
        if ($this->classKnown($fqcn, $scope) || !Composer::isProjectName($psr4, $fqcn)) {
            return true;
        }
        $paths = Composer::candidatePaths($psr4, $fqcn);
        $this->diag($sid, $line, sprintf('undefined class %s: no such class in the project%s', $fqcn, $paths !== [] ? ' (PSR-4 file ' . implode(' or ', $paths) . ' does not exist)' : ''), $this->suggestClass($fqcn));
        return false;
    }

    private function classKnown(string $fqcn, ?string $scope): bool
    {
        $lower = strtolower(ltrim($fqcn, '\\'));
        if ($this->view->classSymbol($fqcn, $scope) !== null || isset(self::$seenClasses[$lower])
            || KnownNames::has($this->view->repoRoot, 'classes', $lower)) {
            return true;
        }
        if (class_exists($fqcn, false) || interface_exists($fqcn, false) || trait_exists($fqcn, false) || enum_exists($fqcn, false)) {
            return true;
        }
        $this->view->index();
        if (isset($this->view->aliases[$lower])) {
            return true;
        }
        $root = $this->view->repoRoot;
        if ($root === null) {
            return true; // cannot tell: never guess
        }
        $namespaceOwned = false;
        $ns = strtolower((string) substr(ltrim($fqcn, '\\'), 0, max(0, (int) strrpos(ltrim($fqcn, '\\'), '\\'))));
        foreach (Composer::candidatePaths($this->view->psr4For($scope), $fqcn) as $rel) {
            if (is_file($root . '/' . $rel)) {
                return true;
            }
            if (is_dir($root . '/' . dirname($rel))) {
                $namespaceOwned = true;
            }
        }
        if (Composer::vendorHasClass($root, $fqcn)) {
            return true;
        }
        if (!$namespaceOwned) {
            // No directory for that namespace here: it may belong to another package that
            // shares the PSR-4 prefix (`GuzzleHttp\Psr7\` next to `GuzzleHttp\`), unless this
            // snapshot itself declares classes in it.
            foreach ($this->view->index()['names'] as $name) {
                $nameNs = strtolower((string) substr($name, 0, max(0, (int) strrpos($name, '\\'))));
                if ($nameNs === $ns) {
                    return false;
                }
            }
            return true;
        }
        return false;
    }

    private function suggestClass(string $fqcn): ?string
    {
        $short = strtolower(substr($fqcn, (int) strrpos('\\' . $fqcn, '\\')));
        $best = null;
        $bestScore = PHP_INT_MAX;
        foreach ($this->view->index()['names'] as $sid => $name) {
            if (!in_array($this->view->kindOf((string) $sid), ['class', 'interface', 'trait', 'enum'], true)) {
                continue;
            }
            $s = strtolower(substr($name, (int) strrpos('\\' . $name, '\\')));
            $score = levenshtein($short, $s);
            if ($score < $bestScore && $score <= max(2, intdiv(strlen($short), 3))) {
                $best = $name;
                $bestScore = $score;
            }
        }
        return $best !== null ? "did you mean {$best}? (import it with `use {$best};`)" : 'create the class first, or import the right one with a `use` line';
    }

    private function didYouMean(string $name, array $candidates): ?string
    {
        $best = null;
        $bestScore = PHP_INT_MAX;
        foreach ($candidates as $c) {
            $score = levenshtein(strtolower($name), strtolower($c));
            if ($score < $bestScore) {
                $best = $c;
                $bestScore = $score;
            }
        }
        return $best !== null && $bestScore <= max(3, intdiv(strlen($name), 2)) ? "did you mean {$best}()?" : null;
    }

    /**
     * Look a method up through the project hierarchy.
     *
     * @return array{status: string, method?: array, owner?: string, candidates: list<string>}
     *   status `found`, `missing` (hierarchy fully known, no magic), or `unknown`
     */
    private function resolveMethod(string $fqcn, string $method, ?string $scope): array
    {
        $lower = strtolower($method);
        $queue = [ltrim($fqcn, '\\')];
        $seen = [];
        $candidates = [];
        while ($queue !== []) {
            $cls = array_shift($queue);
            $key = strtolower($cls);
            if (isset($seen[$key])) {
                continue;
            }
            $seen[$key] = true;
            $info = $this->view->classInfo($cls, $scope);
            if ($info === null || $info->docMagic) {
                return ['status' => 'unknown', 'candidates' => []];
            }
            if (isset($info->methods[$lower])) {
                return ['status' => 'found', 'method' => $info->methods[$lower], 'owner' => $info->fqcn, 'candidates' => []];
            }
            if ($info->magicCall || $info->magicCallStatic) {
                return ['status' => 'unknown', 'candidates' => []];
            }
            foreach ($info->methods as $m) {
                $candidates[] = $m['name'];
            }
            foreach ($info->traits as $t) {
                $queue[] = $t;
            }
            if ($info->parent !== null) {
                $queue[] = $info->parent;
            }
            foreach ($info->interfaces as $i) {
                $queue[] = $i;
            }
        }
        return ['status' => 'missing', 'candidates' => $candidates];
    }

    /** @var array<string, array<string, true>> repo root => lower-case short names that appear after `extends` */
    private static array $extendedOnDisk = [];

    /** Does any project class (in this snapshot, or on disk under the repo root) extend `$fqcn`? */
    private function isExtended(string $fqcn): bool
    {
        $short = strtolower(substr($fqcn, (int) strrpos('\\' . $fqcn, '\\')));
        foreach ($this->view->symbols as $sv) {
            if (($sv['alive'] ?? false) && ($sv['kind'] ?? '') === 'class'
                && preg_match_all('/\bextends\s+\\\\?([A-Za-z0-9_\\\\]+)/', (string) $sv['body'], $m)) {
                foreach ($m[1] as $name) {
                    if (strtolower(substr($name, (int) strrpos('\\' . $name, '\\'))) === $short) {
                        return true;
                    }
                }
            }
        }
        $root = $this->view->repoRoot;
        if ($root === null) {
            return true; // nothing to scan: assume it may be extended
        }
        if (!isset(self::$extendedOnDisk[$root])) {
            $set = [];
            foreach (Importer::collectFiles($root) as $rel) {
                $text = (string) @file_get_contents($root . '/' . $rel);
                if (preg_match_all('/\bclass\s+[A-Za-z0-9_]+\s+extends\s+\\\\?([A-Za-z0-9_\\\\]+)/', $text, $m)) {
                    foreach ($m[1] as $name) {
                        $set[strtolower(substr($name, (int) strrpos('\\' . $name, '\\')))] = true;
                    }
                }
            }
            self::$extendedOnDisk[$root] = $set;
        }
        return isset(self::$extendedOnDisk[$root][$short]);
    }

    /** Method names a symbol probes at runtime (`method_exists($x, 'm')`, `is_callable([$x, 'm'])`). */
    private static function guardedNames(array $nodes): array
    {
        $out = [];
        $calls = (new \PhpParser\NodeFinder())->find($nodes, static fn (Node $n) => $n instanceof Node\Expr\FuncCall
            && $n->name instanceof Node\Name
            && in_array(strtolower($n->name->getLast()), ['method_exists', 'is_callable', 'property_exists'], true));
        foreach ($calls as $call) {
            foreach ((new \PhpParser\NodeFinder())->findInstanceOf($call->args, Node\Scalar\String_::class) as $str) {
                $out[strtolower($str->value)] = true;
            }
        }
        return $out;
    }

    private function checkCall(string $sid, int $line, string $fqcn, string $method, array $args, bool $static, array $fact): void
    {
        $scope = $this->view->scopeOf($sid);
        $info = $this->view->classInfo($fqcn, $scope);
        if ($info === null) {
            return;
        }
        $res = $this->resolveMethod($fqcn, $method, $scope);
        if ($res['status'] === 'missing') {
            // An interface- or abstract-typed receiver may be any implementation; a probed name may not exist by design.
            $open = $info->kind === 'interface' || ($info->abstract && (!$static || ($fact['special'] ?? false)));
            if ($open || isset($this->guarded[strtolower($method)])) {
                return;
            }
            // A non-final class that the project extends may be a polymorphic base
            // (`Notification $n; $n->toMail()`): the method can live in a subclass.
            if (!$static && $info->kind === 'class' && !$info->final && $this->isExtended($info->fqcn)) {
                return;
            }
            $this->diag($sid, $line, sprintf('call to undefined method %s::%s()', ltrim($fqcn, '\\'), $method), $this->didYouMean($method, $res['candidates']));
            return;
        }
        if ($res['status'] === 'found') {
            // Implementations of an interface / abstract method may accept extra arguments.
            $owner = $this->view->classInfo($res['owner'], $scope);
            $method = $res['method'];
            if ($info->kind === 'interface' || $info->abstract || ($owner !== null && ($owner->kind === 'interface' || $method['abstract']))) {
                $method['dynamic_args'] = true;
            }
            $this->checkArity($sid, $line, $res['owner'] . '::' . $method['name'] . '()', $method, $args);
        }
    }

    private function checkNew(string $sid, int $line, array $f): void
    {
        $scope = $this->view->scopeOf($sid);
        $info = $this->view->classInfo($f['fqcn'], $scope);
        if ($info === null) {
            return;
        }
        if ($info->kind !== 'class' || ($info->abstract && !$f['special'])) {
            $what = $info->kind === 'class' ? 'abstract class' : $info->kind;
            $this->diag($sid, $line, sprintf('cannot instantiate %s %s', $what, $info->fqcn));
            return;
        }
        $res = $this->resolveMethod($f['fqcn'], '__construct', $scope);
        if ($res['status'] === 'found') {
            $this->checkArity($sid, $line, 'new ' . $info->fqcn . '()', $res['method'], $f['args']);
        } elseif ($res['status'] === 'missing') {
            // No constructor anywhere in a fully-known hierarchy: zero required arguments.
            $this->checkArity($sid, $line, 'new ' . $info->fqcn . '()', ['name' => '__construct', 'params' => [], 'dynamic_args' => true], $f['args']);
        }
    }

    private function checkFunction(string $sid, int $line, array $f): void
    {
        $scope = $this->view->scopeOf($sid);
        $target = Analyzer::functionSymbol($this->view, $f, $scope);
        if ($target === null) {
            $name = ltrim($f['name'], '\\');
            if ($f['qualified'] && Composer::isProjectName($this->view->psr4For($scope), $name) && !function_exists($name)
                && $this->view->repoRoot !== null
                && !KnownNames::has($this->view->repoRoot, 'functions', strtolower($name))
                && !KnownNames::functionOnDisk($this->view->repoRoot, $name)) {
                $this->diag($sid, $line, "call to undefined function {$name}()");
            }
            return;
        }
        $fn = $this->view->functionNode($target);
        if ($fn === null) {
            return;
        }
        $short = strtolower($fn->name->toString());
        if (in_array($short, self::LARAVEL_HELPERS, true) || function_exists($short)) {
            return; // a helper guarded by function_exists may never be the one that runs
        }
        $method = ClassInfo::methodOf($fn);
        $this->checkArity($sid, $line, ($this->view->index()['names'][$target] ?? $fn->name->toString()) . '()', $method, $f['args']);
    }

    private function checkConst(string $sid, int $line, string $fqcn, string $name): void
    {
        $scope = $this->view->scopeOf($sid);
        $queue = [ltrim($fqcn, '\\')];
        $seen = [];
        $first = null;
        while ($queue !== []) {
            $cls = array_shift($queue);
            if (isset($seen[strtolower($cls)])) {
                continue;
            }
            $seen[strtolower($cls)] = true;
            $info = $this->view->classInfo($cls, $scope);
            if ($info === null || $info->docMagic) {
                return;
            }
            $first ??= $info;
            if (isset($info->constants[$name])) {
                return;
            }
            array_push($queue, ...$info->traits, ...$info->interfaces);
            if ($info->parent !== null) {
                $queue[] = $info->parent;
            }
        }
        if ($first !== null) {
            $what = $first->kind === 'enum' ? 'enum case or constant' : 'class constant';
            $this->diag($sid, $line, sprintf('undefined %s %s::%s', $what, $first->fqcn, $name), $this->didYouMeanConst($name, $first));
        }
    }

    private function didYouMeanConst(string $name, ClassInfo $info): ?string
    {
        $best = null;
        $bestScore = PHP_INT_MAX;
        foreach (array_keys($info->constants) as $c) {
            $score = levenshtein(strtolower($name), strtolower((string) $c));
            if ($score < $bestScore) {
                $best = (string) $c;
                $bestScore = $score;
            }
        }
        return $best !== null ? "did you mean {$info->fqcn}::{$best}?" : null;
    }

    /** @param list<Node\Arg|Node\VariadicPlaceholder> $args */
    private function checkArity(string $sid, int $line, string $label, array $method, array $args): void
    {
        $positional = 0;
        $named = [];
        foreach ($args as $a) {
            if (!$a instanceof Node\Arg || $a->unpack) {
                return; // first-class callable `f(...)` or `...$spread`: not checkable
            }
            if ($a->name !== null) {
                $named[$a->name->toString()] = true;
            } else {
                $positional++;
            }
        }
        $params = $method['params'];
        $variadic = $params !== [] && end($params)['variadic'];
        $required = count(array_filter($params, static fn ($p) => $p['required']));
        $sig = ClassInfo::signature($method);
        foreach ($named as $n => $_) {
            $exists = false;
            foreach ($params as $p) {
                if ($p['name'] === $n && !$p['variadic']) {
                    $exists = true;
                }
            }
            if (!$exists && !$variadic) {
                $this->diag($sid, $line, sprintf('unknown named argument $%s in call to %s', $n, $label), 'signature: ' . $sig);
                return;
            }
        }
        foreach ($params as $i => $p) {
            if ($p['variadic']) {
                break;
            }
            if ($p['required'] && $i >= $positional && !isset($named[$p['name']])) {
                $passed = $positional + count($named);
                $this->diag($sid, $line, sprintf('too few arguments to %s: %d passed, %d required (missing $%s)', $label, $passed, $required, $p['name']), 'signature: ' . $sig);
                return;
            }
        }
        if (!$variadic && !($method['dynamic_args'] ?? false) && $positional > count($params)) {
            $this->diag($sid, $line, sprintf('too many arguments to %s: %d passed, at most %d accepted', $label, $positional, count($params)), 'signature: ' . $sig);
        }
    }
}
