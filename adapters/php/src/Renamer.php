<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

use PhpParser\Node;

/**
 * Token-aware rename of one PHP name inside a symbol body (or a `use` line).
 *
 * Renamed: identifier tokens equal to `old_name` that name a class, interface, trait, enum,
 * function or global constant: declarations (`class Old`, top-level `function old`), uses
 * (`new Old`, `Old::x()`, `old()`, type hints, `extends Old`, attributes `#[Old]`), and the LAST
 * segment of a qualified name (`\App\Models\Old`, `use App\Models\Old;`, `use App\Models\{Old}`).
 *
 * Never renamed: strings (including heredoc text and `'Old@index'`), comments and PHPDoc,
 * `$variables`, member names after `->`, `?->` or `::`, method / class-constant / enum-case /
 * property declarations inside a class body, named arguments (`f(old: 1)`), namespace segments
 * other than the last, and longer identifiers that merely contain `old_name`.
 * The match is case-sensitive. A method body (a `method` symbol) is lexed as a class member, so
 * its own `function old()` declaration is never taken for a global function.
 *
 * `renameMethod` renames a METHOD (`old_name` = `Class::method`): see there.
 */
final class Renamer
{
    /** @return array{body: string, replacements: int} */
    public static function rename(string $body, string $old, string $new): array
    {
        if ($old === '' || $old === $new || !str_contains($body, $old)) {
            return ['body' => $body, 'replacements' => 0];
        }
        if (!preg_match('/^[A-Za-z_\x80-\xff][A-Za-z0-9_\x80-\xff]*$/', $new)) {
            throw new \InvalidArgumentException("rename_symbol_body: `{$new}` is not a valid PHP identifier");
        }
        $prefix = Layout::startsWithOpenTag(ltrim($body)) ? '' : "<?php\n";
        $tokens = \PhpToken::tokenize($prefix . $body);
        $shift = strlen($prefix);

        $significant = [];
        foreach ($tokens as $i => $t) {
            if (!$t->isIgnorable()) {
                $significant[] = $i;
            }
        }
        $edits = [];
        // Brace depth bookkeeping to know when we are directly inside a class-like body.
        $depth = 0;
        $classDepths = Layout::isMethodSnippet($body) ? [0] : []; // depths at which a class-like body was opened
        $pendingClass = false;
        $parenStack = [];
        $n = count($significant);
        for ($k = 0; $k < $n; $k++) {
            $t = $tokens[$significant[$k]];
            $prev = $k > 0 ? $tokens[$significant[$k - 1]] : null;
            $next = $k + 1 < $n ? $tokens[$significant[$k + 1]] : null;

            if ($t->is([\T_CLASS, \T_INTERFACE, \T_TRAIT, \T_ENUM]) && !($prev !== null && $prev->is(\T_DOUBLE_COLON))) {
                $pendingClass = true;
            }
            if ($t->text === '{' || $t->is([\T_CURLY_OPEN, \T_DOLLAR_OPEN_CURLY_BRACES])) {
                $depth++;
                if ($pendingClass && $t->text === '{') {
                    $classDepths[] = $depth;
                    $pendingClass = false;
                }
                continue;
            }
            if ($t->text === '}') {
                if ($classDepths !== [] && end($classDepths) === $depth) {
                    array_pop($classDepths);
                }
                $depth--;
                continue;
            }
            if ($t->text === '(') {
                $parenStack[] = $prev !== null && ($prev->is([\T_STRING, \T_NAME_QUALIFIED, \T_NAME_FULLY_QUALIFIED, \T_NAME_RELATIVE, \T_VARIABLE, \T_STATIC, \T_NEW]) || $prev->text === ')' || $prev->text === ']');
                continue;
            }
            if ($t->text === ')') {
                array_pop($parenStack);
                continue;
            }
            $inClassBody = $classDepths !== [] && end($classDepths) === $depth;

            if ($t->is(\T_STRING)) {
                if ($t->text !== $old) {
                    continue;
                }
                if ($prev !== null && $prev->is([\T_OBJECT_OPERATOR, \T_NULLSAFE_OBJECT_OPERATOR, \T_DOUBLE_COLON, \T_NAMESPACE])) {
                    continue;
                }
                if ($inClassBody && $prev !== null && $prev->is([\T_FUNCTION, \T_CONST, \T_CASE, \T_FN])) {
                    continue;
                }
                if ($inClassBody && $prev !== null && $prev->text === '&' && $k > 1 && $tokens[$significant[$k - 2]]->is(\T_FUNCTION)) {
                    continue;
                }
                // `const A = 1, Old = 2;` inside a class body.
                if ($inClassBody && $next !== null && $next->text === '=') {
                    continue;
                }
                // Named argument `f(old: 1)` (but not `Old::x`).
                if ($next !== null && $next->text === ':' && $prev !== null && ($prev->text === '(' || $prev->text === ',')
                    && $parenStack !== [] && end($parenStack)) {
                    continue;
                }
                $edits[] = [$t->pos, strlen($t->text)];
                continue;
            }
            if ($t->is([\T_NAME_QUALIFIED, \T_NAME_FULLY_QUALIFIED, \T_NAME_RELATIVE])) {
                $cut = strrpos($t->text, '\\');
                $last = $cut === false ? $t->text : substr($t->text, $cut + 1);
                if ($last === $old && !($prev !== null && $prev->is(\T_NAMESPACE))) {
                    $edits[] = [$t->pos + $cut + 1, strlen($last)];
                }
            }
        }
        $out = $prefix . $body;
        usort($edits, static fn ($a, $b) => $b[0] <=> $a[0]);
        foreach ($edits as [$pos, $len]) {
            $out = substr($out, 0, $pos) . $new . substr($out, $pos + $len);
        }
        return ['body' => substr($out, $shift), 'replacements' => count($edits)];
    }

    /** `[old_name, new_name, Class::method]` of the method rename in progress (see `renameSymbolBody`). */
    private static ?array $methodRename = null;

    /**
     * `rename_symbol_body`. The engine sends the definition first (`is_definition`), then each
     * caller, all with the symbol's display name as `old_name`. A method's display name is
     * `Class::method` after an import but a bare `method` after a create or an earlier rename,
     * and its `Class::` prefix goes stale when the class is renamed. So the class is taken from
     * the definition body itself (the class this process last saw it in) and reused for the
     * caller bodies of the same rename.
     *
     * @return array{body: string, replacements: int}
     */
    public static function renameSymbolBody(string $body, string $old, string $new, bool $isDefinition): array
    {
        if ($isDefinition) {
            self::$methodRename = null;
            $qualified = null;
            if (Layout::isMethodSnippet($body)) {
                $host = View::learnedHost($body)['fqcn'] ?? null;
                $qualified = ($host ?? (str_contains($old, '::') ? substr($old, 0, (int) strrpos($old, '::')) : '?')) . '::' . Model::methodName($old);
            } elseif (str_contains($old, '::')) {
                $qualified = $old;
            }
            if ($qualified === null) {
                return self::rename($body, $old, $new);
            }
            self::$methodRename = [$old, $new, $qualified];
            return self::renameMethod($body, $qualified, $new, true);
        }
        if (self::$methodRename !== null && self::$methodRename[0] === $old && self::$methodRename[1] === $new) {
            return self::renameMethod($body, self::$methodRename[2], $new, false);
        }
        return str_contains($old, '::') ? self::renameMethod($body, $old, $new, false) : self::rename($body, $old, $new);
    }

    /**
     * Rename method `Class::old` to `new` inside one body, using the AST.
     *
     * Renamed: the declaration `function old` (definition body only); calls the adapter can tie to
     * `Class` (`$typed->old()`, `$this->prop->old()`, `$this->old()`, `self::` / `static::` /
     * `parent::old()`, `Class::old()`, first-class callables); `[Class::class, 'old']` callables
     * and route tuples; `'Class@old'` strings; and string actions of
     * `Route::controller(Class::class)` groups. A receiver is typed exactly as for `refs`, with the
     * body's class known from earlier snapshots of this process. A call on an untyped receiver is
     * never renamed: if it really was `Class::old`, validation reports the stale call.
     *
     * @return array{body: string, replacements: int}
     */
    public static function renameMethod(string $body, string $old, string $new, bool $isDefinition): array
    {
        $cut = strrpos($old, '::');
        $method = substr($old, $cut + 2);
        $classPart = ltrim(substr($old, 0, $cut), '\\');
        $classShort = substr($classPart, (int) strrpos('\\' . $classPart, '\\'));
        if ($method === '' || $method === $new || stripos($body, $method) === false) {
            return ['body' => $body, 'replacements' => 0];
        }
        if (!preg_match('/^[A-Za-z_\x80-\xff][A-Za-z0-9_\x80-\xff]*$/', $new)) {
            throw new \InvalidArgumentException("rename_symbol_body: `{$new}` is not a valid PHP identifier");
        }
        $snippet = Layout::isMethodSnippet($body);
        if ($snippet) {
            [$pre, $post] = Layout::methodWrap();
            $prefix = "<?php\n" . $pre;
        } else {
            $prefix = Layout::startsWithOpenTag(ltrim($body)) ? '' : "<?php\n";
            $post = '';
        }
        $text = $prefix . $body . $post;
        $parsed = Parsing::parseResolved($text);
        if ($parsed['error'] !== null) {
            return ['body' => $body, 'replacements' => 0];
        }
        $nodes = Parsing::flatten($parsed['stmts']);
        $learned = View::learnedHost($body);
        $host = $learned['fqcn'] ?? null;
        // Classes are looked up in the package that declares the body's class (when known).
        $scope = $learned['scope'] ?? null;
        if ($snippet) {
            foreach ($nodes as $n) {
                if ($n instanceof Node\Stmt\Class_ && $n->name?->toString() === Layout::HOST) {
                    $nodes = $n->stmts;
                    break;
                }
            }
            // The definition's own `$this->old()` / `self::old()` mean the renamed method.
            if ($host === null && $isDefinition) {
                $host = $classPart;
            }
        }
        $short = static fn (?string $fq): string => $fq === null ? '' : strtolower(substr(ltrim($fq, '\\'), (int) strrpos('\\' . ltrim($fq, '\\'), '\\')));
        $isClass = static fn (?string $fq): bool => $fq !== null && $short($fq) === strtolower($classShort);
        // Classes declared in the body itself (an unsplit class) are known exactly.
        $local = [];
        foreach ((new \PhpParser\NodeFinder())->findInstanceOf($nodes, Node\Stmt\ClassLike::class) as $cl) {
            if (isset($cl->namespacedName)) {
                $local[strtolower($cl->namespacedName->toString())] = ClassInfo::fromNode($cl, $cl->namespacedName->toString());
            }
        }
        $lookup = static fn (string $fq) => $local[strtolower(ltrim($fq, '\\'))] ?? View::learnedClass($fq, $scope);
        $info = $host !== null ? $lookup($host) : null;
        $walker = CodeWalker::runWithScope($nodes, $host, $info?->parent, $info?->kind === 'trait', $lookup);

        $edits = [];
        $at = static function (int $pos, int $len) use (&$edits): void {
            $edits[$pos] = $len;
        };
        $methodLen = strlen($method);
        foreach ($walker->facts as $f) {
            if (!in_array($f['type'], ['method_call', 'static_call'], true) || strcasecmp($f['method'], $method) !== 0) {
                continue;
            }
            // Calls through `$this` inside a closure count, exactly as they do for `refs`.
            if ($isClass($f['fqcn']) || ($host !== null && strcasecmp(ltrim($f['fqcn'], '\\'), ltrim($host, '\\')) === 0 && self::sameHierarchy($host, $classPart, $scope))) {
                $at($f['node']->name->getStartFilePos(), $methodLen);
            }
        }
        $finder = new \PhpParser\NodeFinder();
        if ($isDefinition) {
            foreach ($finder->findInstanceOf($nodes, Node\Stmt\ClassMethod::class) as $m) {
                if (strcasecmp($m->name->toString(), $method) === 0) {
                    $at($m->name->getStartFilePos(), strlen($m->name->toString()));
                    break;
                }
            }
        }
        // `[Class::class, 'old']` and `'Class@old'`.
        foreach ($finder->find($nodes, static fn ($n) => $n instanceof Node\Expr\Array_ || $n instanceof Node\Scalar\String_) as $n) {
            if ($n instanceof Node\Expr\Array_) {
                if (count($n->items) === 2 && $n->items[0]?->value instanceof Node\Expr\ClassConstFetch
                    && $n->items[0]->value->class instanceof Node\Name && $isClass($n->items[0]->value->class->toString())
                    && $n->items[1]?->value instanceof Node\Scalar\String_ && $n->items[1]->value->value === $method) {
                    self::stringEdit($text, $n->items[1]->value, 0, $methodLen, $at);
                }
                continue;
            }
            $v = $n->value;
            $atSign = strpos($v, '@');
            if ($atSign !== false && substr($v, $atSign + 1) === $method && $isClass(substr($v, 0, $atSign))) {
                self::stringEdit($text, $n, $atSign + 1, $methodLen, $at);
            }
        }
        // `Route::controller(Class::class)->group(fn () => Route::get('/x', 'old'))`.
        foreach (Routes::extract($nodes, '') as $route) {
            if ($route['method_node'] instanceof Node\Scalar\String_ && $route['method_node']->value === $method && $isClass($route['class'])) {
                self::stringEdit($text, $route['method_node'], 0, $methodLen, $at);
            }
        }
        if ($edits === []) {
            return ['body' => $body, 'replacements' => 0];
        }
        krsort($edits);
        foreach ($edits as $pos => $len) {
            $text = substr($text, 0, $pos) . $new . substr($text, $pos + $len);
        }
        $out = substr($text, strlen($prefix), strlen($text) - strlen($prefix) - strlen($post));
        return ['body' => $out, 'replacements' => count($edits)];
    }

    /** Edit `$len` bytes at `$offset` of a plain (escape-free) single- or double-quoted string literal. */
    private static function stringEdit(string $text, Node\Scalar\String_ $s, int $offset, int $len, \Closure $at): void
    {
        $start = $s->getStartFilePos();
        $raw = substr($text, $start, $s->getEndFilePos() - $start + 1);
        if (strlen($raw) < 2 || !in_array($raw[0], ["'", '"'], true) || substr($raw, 1, -1) !== $s->value) {
            return;
        }
        $at($start + 1 + $offset, $len);
    }

    /** `$host` is `$class` or (by ClassInfo learned for package scope `$scope`) extends / uses it. */
    private static function sameHierarchy(string $host, string $class, ?string $scope): bool
    {
        $want = strtolower(substr($class, (int) strrpos('\\' . $class, '\\')));
        $queue = [$host];
        $seen = [];
        while ($queue !== []) {
            $cls = ltrim(array_shift($queue), '\\');
            if (isset($seen[strtolower($cls)])) {
                continue;
            }
            $seen[strtolower($cls)] = true;
            if (strtolower(substr($cls, (int) strrpos('\\' . $cls, '\\'))) === $want) {
                return true;
            }
            $info = View::learnedClass($cls, $scope);
            if ($info === null) {
                continue;
            }
            array_push($queue, ...$info->traits);
            if ($info->parent !== null) {
                $queue[] = $info->parent;
            }
        }
        return false;
    }
}
