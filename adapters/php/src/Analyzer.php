<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

use PhpParser\Node;
use PhpParser\Node\Expr;
use PhpParser\Node\Stmt;
use PhpParser\PrettyPrinter;

/** Per-symbol `refs` edges, contract surface and route table. */
final class Analyzer
{
    private static ?PrettyPrinter\Standard $printer = null;

    public static function walker(View $view, string $sid): ?CodeWalker
    {
        return $view->walker($sid);
    }

    /**
     * Resolve a function call name made from repo-relative path `$scope` to a project function
     * symbol (namespaced first, then global; the declaration in the caller's own Composer package
     * when several packages declare the name).
     */
    public static function functionSymbol(View $view, array $fact, ?string $scope): ?string
    {
        $candidates = array_filter([$fact['namespaced'] !== null ? strtolower($fact['namespaced']) : null, strtolower(ltrim($fact['name'], '\\'))]);
        return self::firstSymbol($view, 'functions', $candidates, $scope);
    }

    /** Resolve a constant name like `functionSymbol` (constant names are case-sensitive). */
    public static function constantSymbol(View $view, array $fact, ?string $scope): ?string
    {
        return self::firstSymbol($view, 'constants', array_filter([$fact['namespaced'], ltrim($fact['name'], '\\')]), $scope);
    }

    /** First candidate name declared in the snapshot, else first one learned out of slice. @param array<string> $candidates */
    private static function firstSymbol(View $view, string $kind, array $candidates, ?string $scope): ?string
    {
        foreach ($candidates as $c) {
            if (($s = $view->indexedSymbol($kind, $c, $scope)) !== null) {
                return $s;
            }
        }
        foreach ($candidates as $c) {
            if (($k = $view->knownSymbol($kind, $c, $scope)) !== null) {
                return $k;
            }
        }
        return null;
    }

    /** Controller class symbol of a route action class name (`'C@m'` strings fall back to `App\Http\Controllers\C`). */
    public static function routeClassSymbol(View $view, string $class, ?string $scope): ?string
    {
        return $view->classTarget($class, $scope)
            ?? (str_contains($class, '\\') ? null : $view->classTarget('App\\Http\\Controllers\\' . $class, $scope));
    }

    /** FQCN a route action class name denotes (same fallback as `routeClassSymbol`). */
    public static function routeClassName(View $view, string $class, ?string $scope): string
    {
        if ($view->classTarget($class, $scope) === null && !str_contains($class, '\\')
            && $view->classTarget('App\\Http\\Controllers\\' . $class, $scope) !== null) {
            return 'App\\Http\\Controllers\\' . $class;
        }
        return ltrim($class, '\\');
    }

    /** @return list<array{to: string, kind: string}> */
    public static function edges(View $view, string $sid): array
    {
        $walker = self::walker($view, $sid);
        if ($walker === null) {
            return [];
        }
        $edges = [];
        $scope = $view->scopeOf($sid);
        // A method depends on its own class shell through `parent_id` already.
        $host = $view->hostOf($sid);
        $add = static function (?string $to, string $kind) use (&$edges, $sid, $host): void {
            if ($to !== null && $to !== $sid && $to !== $host) {
                $edges[] = ['to' => $to, 'kind' => $kind];
            }
        };
        $unresolved = static function (string $name) use (&$edges, $view, $scope): void {
            // A project-namespace name with no known symbol: an `Unresolved` edge records it
            // (SACE reports these as `callers` coverage) without claiming a symbol id.
            if (Composer::isProjectName($view->psr4For($scope), $name)) {
                $edges[] = ['to' => ltrim($name, '\\'), 'kind' => 'Unresolved'];
            }
        };
        foreach ($walker->facts as $f) {
            switch ($f['type']) {
                case 'class_ref':
                    $target = $view->classTarget($f['fqcn'], $scope);
                    $target !== null ? $add($target, $f['edge']) : $unresolved($f['fqcn']);
                    break;
                case 'invoke_call':
                case 'method_call':
                    $add($view->classTarget($f['fqcn'], $scope), 'Calls');
                    $add($view->methodTarget($f['fqcn'], $f['method'], $scope), 'Calls');
                    if ($f['via_prop'] !== null) {
                        // `$this->prop->m()`: the receiver type comes from whoever declares `prop`.
                        $add($view->propertyOwnerSymbol($f['via_prop'][0], $f['via_prop'][1], $scope), 'References');
                    }
                    break;
                case 'static_call':
                    $add($view->methodTarget($f['fqcn'], $f['method'], $scope), 'Calls');
                    break;
                case 'new':
                    $add($view->methodTarget($f['fqcn'], '__construct', $scope), 'Calls');
                    break;
                case 'func_call':
                    $fn = self::functionSymbol($view, $f, $scope);
                    $fn !== null ? $add($fn, 'Calls') : ($f['qualified'] ? $unresolved($f['name']) : null);
                    break;
                case 'const_ref':
                    $add(self::constantSymbol($view, $f, $scope), 'References');
                    break;
                case 'ability':
                    // `authorize('update', $post)` / `->can(..)` / `Gate::allows(..)`: Laravel runs
                    // the model's policy method. Only an existing policy method gets an edge.
                    [$policy, $method] = self::policyTarget($view, $f['model'], $f['ability'], $scope);
                    if ($method !== null) {
                        $add($policy, 'References');
                        $add($method, 'Calls');
                    }
                    break;
            }
        }
        foreach (self::routes($view, $sid) as $route) {
            if ($route['class'] !== null) {
                $target = self::routeClassSymbol($view, $route['class'], $scope);
                $target !== null ? $add($target, 'Calls') : $unresolved($route['class']);
                if ($target !== null && $route['class_method'] !== null) {
                    $add($view->methodTarget(self::routeClassName($view, $route['class'], $scope), $route['class_method'], $scope), 'Calls');
                }
            }
        }
        return Model::sortEdges($edges);
    }

    /**
     * Laravel policy dispatch for `$ability` on `$model`: the policy class symbol and the method
     * symbol it runs (`view-any` => `viewAny`), each null when absent. An explicit registration
     * (`Gate::policy(..)`, `$policies`) wins; otherwise the policy is the first existing class of
     * Laravel's default guesses (`Gate::guessPolicyName`), most specific first: for
     * `App\Models\Post` `App\Models\Policies\PostPolicy`, then `App\Policies\PostPolicy`.
     *
     * @return array{0: ?string, 1: ?string}
     */
    public static function policyTarget(View $view, string $model, string $ability, ?string $scope): array
    {
        $model = ltrim($model, '\\');
        $method = str_contains($ability, '-') ? lcfirst(str_replace(' ', '', ucwords(str_replace('-', ' ', $ability)))) : $ability;
        $registered = self::policyRegistrations($view)[strtolower($model)] ?? null;
        foreach ($registered !== null ? [$registered] : self::policyCandidates($model) as $policy) {
            $sid = $view->classTarget($policy, $scope);
            if ($sid !== null) {
                return [$sid, $view->methodTarget($policy, $method, $scope)];
            }
        }
        return [null, null];
    }

    /**
     * Explicit policy registrations, lower-case model FQCN => policy FQCN: `Gate::policy(M::class,
     * P::class)` anywhere, and `$policies = [M::class => P::class]` properties (AuthServiceProvider).
     * Cached per view. Registrations seen in earlier snapshots of the same repo are remembered per
     * symbol, so a slice without the provider still resolves them.
     *
     * @return array<string, string>
     */
    public static function policyRegistrations(View $view): array
    {
        static $maps = null;
        static $learned = [];
        $maps ??= new \WeakMap();
        if (isset($maps[$view])) {
            return $maps[$view];
        }
        $root = (string) $view->repoRoot;
        $finder = new \PhpParser\NodeFinder();
        $own = [];
        foreach ($view->symbols as $sid => $sv) {
            $sid = (string) $sid;
            unset($learned[$root][$sid]);
            if (!($sv['alive'] ?? false) || !$view->isPhp((string) ($sv['container_id'] ?? ''))
                || stripos((string) ($sv['body'] ?? ''), 'polic') === false) {
                continue;
            }
            $ast = $view->symbolAst($sid);
            if ($ast === null || $ast['error'] !== null) {
                continue;
            }
            $found = [];
            foreach ($finder->find($ast['nodes'], static fn ($n) => $n instanceof Expr\StaticCall || $n instanceof Stmt\Property) as $n) {
                if ($n instanceof Expr\StaticCall) {
                    if ($n->class instanceof Node\Name && $n->name instanceof Node\Identifier && $n->name->toLowerString() === 'policy'
                        && in_array($n->class->toLowerString(), ['gate', 'illuminate\\support\\facades\\gate'], true)) {
                        $m = self::policyClassName($n->args[0] ?? null);
                        $p = self::policyClassName($n->args[1] ?? null);
                        if ($m !== null && $p !== null) {
                            $found[strtolower($m)] = $p;
                        }
                    }
                    continue;
                }
                foreach ($n->props as $prop) {
                    if ($prop->name->toString() !== 'policies' || !$prop->default instanceof Expr\Array_) {
                        continue;
                    }
                    foreach ($prop->default->items as $item) {
                        $m = self::policyClassName($item?->key);
                        $p = self::policyClassName($item?->value);
                        if ($m !== null && $p !== null) {
                            $found[strtolower($m)] = $p;
                        }
                    }
                }
            }
            if ($found !== []) {
                $own[$sid] = $found;
            }
        }
        foreach ($own as $sid => $found) {
            $learned[$root][$sid] = $found;
        }
        $out = [];
        foreach (($view->complete ? [] : ($learned[$root] ?? [])) + $own as $found) {
            $out = $found + $out;
        }
        return $maps[$view] = $out;
    }

    /** Class named by a registration operand: `X::class` or a class-name string. */
    private static function policyClassName(?Node $e): ?string
    {
        if ($e instanceof Node\Arg) {
            $e = $e->unpack ? null : $e->value;
        }
        if ($e instanceof Expr\ClassConstFetch && $e->class instanceof Node\Name && $e->name instanceof Node\Identifier
            && $e->name->toLowerString() === 'class' && !in_array($e->class->toLowerString(), ['self', 'static', 'parent'], true)) {
            return $e->class->toString();
        }
        if ($e instanceof Node\Scalar\String_ && preg_match('/^\\\\?[A-Za-z_][A-Za-z0-9_]*(\\\\[A-Za-z_][A-Za-z0-9_]*)+$/', $e->value) === 1) {
            return ltrim($e->value, '\\');
        }
        return null;
    }

    /** Laravel's default policy class guesses for `$model`, in lookup order. @return list<string> */
    public static function policyCandidates(string $model): array
    {
        $cut = strrpos($model, '\\');
        if ($cut === false) {
            return ['Policies\\' . $model . 'Policy'];
        }
        $dir = substr($model, 0, $cut);
        $base = substr($model, $cut + 1) . 'Policy';
        $segments = explode('\\', $dir);
        $out = [];
        for ($i = count($segments); $i >= 1; $i--) {
            $out[] = implode('\\', array_slice($segments, 0, $i)) . '\\Policies\\' . $base;
        }
        if (str_contains($dir, '\\Models\\')) {
            // `App\Models\Billing\Invoice` => `App\Models\Policies\Billing\..`, `App\Policies\Billing\..`
            array_unshift($out, str_replace('\\Models\\', '\\Models\\Policies\\', $dir) . '\\' . $base, str_replace('\\Models\\', '\\Policies\\', $dir) . '\\' . $base);
        }
        return array_values(array_unique($out));
    }

    /** Rows of `extract_routes` for one symbol. @return list<array> */
    public static function routeRows(View $view, string $sid): array
    {
        $scope = $view->scopeOf($sid);
        $routes = self::routes($view, $sid);
        if ($routes === []) {
            return [];
        }
        $ast = $view->symbolAst($sid);
        $rows = [];
        foreach ($routes as $r) {
            $class = $r['class'] !== null ? self::routeClassName($view, $r['class'], $scope) : null;
            $rows[] = [
                'method' => $r['method'], 'uri' => $r['uri'], 'action' => $r['action'], 'name' => $r['name'],
                'controller_symbol' => $r['class'] !== null ? self::routeClassSymbol($view, $r['class'], $scope) : null,
                'action_symbol' => $class !== null && $r['class_method'] !== null ? $view->methodTarget($class, $r['class_method'], $scope) : null,
                'symbol_id' => $sid,
                'line' => $ast !== null ? View::bodyLine($ast, $r['node']->getStartFilePos()) : 1,
            ];
        }
        return $rows;
    }

    /** @return list<array> */
    public static function routes(View $view, string $sid): array
    {
        $sv = $view->symbols[$sid] ?? null;
        // Any file may register routes; only bodies that mention `Route` / `$router` are walked.
        if ($sv === null || stripos((string) ($sv['body'] ?? ''), 'route') === false) {
            return [];
        }
        $ast = $view->symbolAst($sid);
        if ($ast === null || $ast['error'] !== null) {
            return [];
        }
        $path = (string) ($view->containers[$sv['container_id']]['path_meta'] ?? '');
        $prefix = RoutePrefixes::for($view->repoRoot, $path);
        return Routes::extract($ast['nodes'], $prefix['prefix'], $prefix['name'], $path);
    }

    /** Contract surface: declaration stubs (signatures, no bodies) plus the route table. */
    public static function surface(View $view, string $sid): string
    {
        $ast = $view->symbolAst($sid);
        if ($ast === null) {
            return '';
        }
        if ($ast['error'] !== null) {
            return (string) ($view->symbols[$sid]['contract']['surface'] ?? '');
        }
        $parts = [];
        foreach ($ast['nodes'] as $node) {
            $stub = self::stub($node);
            if ($stub !== null && $stub !== '') {
                $parts[] = $stub;
            }
        }
        $routes = Routes::surface(self::routes($view, $sid));
        if ($routes !== '') {
            $parts[] = $routes;
        }
        return implode("\n", $parts);
    }

    private static function printer(): PrettyPrinter\Standard
    {
        return self::$printer ??= new PrettyPrinter\Standard(['shortArraySyntax' => true]);
    }

    private static function dots(): Expr
    {
        return new Expr\ConstFetch(new Node\Name('...'));
    }

    public static function stub(Node $node): ?string
    {
        if ($node instanceof Stmt\Namespace_) {
            $parts = array_filter(array_map([self::class, 'stub'], $node->stmts));
            return implode("\n", $parts);
        }
        if ($node instanceof Stmt\If_ && ($g = Layout::guardedFunction($node)) !== null) {
            return self::stub($g);
        }
        if ($node instanceof Stmt\Function_) {
            $fn = new Stmt\Function_($node->name, [
                'byRef' => $node->byRef, 'params' => self::params($node->params),
                'returnType' => $node->returnType, 'stmts' => [],
            ]);
            $text = self::printer()->prettyPrint([$fn]);
            return preg_replace('/\s*\{\s*\}\s*$/', ';', $text);
        }
        if ($node instanceof Stmt\ClassMethod) {
            // A method symbol's contract is its own full signature (private ones too: their
            // callers are sibling methods, which must re-validate when it changes).
            return self::printer()->prettyPrint([new Stmt\ClassMethod($node->name, [
                'flags' => $node->flags, 'byRef' => $node->byRef, 'params' => self::params($node->params),
                'returnType' => $node->returnType, 'stmts' => null,
            ])]);
        }
        if ($node instanceof Stmt\Const_) {
            return implode("\n", array_map(static fn ($c) => 'const ' . $c->name->toString() . ' = ...;', $node->consts));
        }
        if ($node instanceof Stmt\Expression && ($d = Layout::defineName($node)) !== null) {
            return "define('" . $d . "', ...);";
        }
        if ($node instanceof Stmt\Return_ && $node->expr instanceof Expr\New_ && $node->expr->class instanceof Stmt\Class_) {
            $cls = $node->expr->class;
            $members = self::memberStubs($cls->stmts);
            $text = self::printer()->prettyPrint([new Stmt\Class_(null, ['extends' => $cls->extends, 'implements' => $cls->implements, 'stmts' => $members])]);
            return 'return new ' . ltrim($text);
        }
        if ($node instanceof Stmt\ClassLike && $node->name !== null) {
            $members = self::memberStubs($node->stmts);
            $stub = match (true) {
                $node instanceof Stmt\Class_ => new Stmt\Class_($node->name, ['flags' => $node->flags, 'extends' => $node->extends, 'implements' => $node->implements, 'stmts' => $members]),
                $node instanceof Stmt\Interface_ => new Stmt\Interface_($node->name, ['extends' => $node->extends, 'stmts' => $members]),
                $node instanceof Stmt\Trait_ => new Stmt\Trait_($node->name, ['stmts' => $members]),
                $node instanceof Stmt\Enum_ => new Stmt\Enum_($node->name, ['scalarType' => $node->scalarType, 'implements' => $node->implements, 'stmts' => $members]),
                default => null,
            };
            return $stub === null ? null : self::printer()->prettyPrint([$stub]);
        }
        return null;
    }

    /** @param list<Node\Param> $params @return list<Node\Param> */
    private static function params(array $params): array
    {
        $out = [];
        foreach ($params as $p) {
            $out[] = new Node\Param($p->var, $p->default !== null ? self::dots() : null, $p->type, $p->byRef, $p->variadic, [], $p->flags);
        }
        return $out;
    }

    /**
     * Public / protected members, plus every property (its type decides what sibling methods'
     * `$this->prop->m()` calls resolve to), without bodies, defaults or attributes.
     */
    private static function memberStubs(array $stmts): array
    {
        $out = [];
        foreach ($stmts as $s) {
            if ($s instanceof Stmt\TraitUse) {
                $out[] = new Stmt\TraitUse($s->traits, $s->adaptations);
            } elseif ($s instanceof Stmt\EnumCase) {
                $out[] = new Stmt\EnumCase($s->name, $s->expr);
            } elseif ($s instanceof Stmt\ClassConst && !$s->isPrivate()) {
                $consts = array_map(static fn ($c) => new Node\Const_($c->name, self::dots()), $s->consts);
                $out[] = new Stmt\ClassConst($consts, $s->flags, [], [], $s->type);
            } elseif ($s instanceof Stmt\Property) {
                $props = array_map(static fn ($p) => new Node\PropertyItem($p->name), $s->props);
                $out[] = new Stmt\Property($s->flags, $props, [], $s->type);
            } elseif ($s instanceof Stmt\ClassMethod && !$s->isPrivate()) {
                $out[] = new Stmt\ClassMethod($s->name, [
                    'flags' => $s->flags, 'byRef' => $s->byRef, 'params' => self::params($s->params),
                    'returnType' => $s->returnType, 'stmts' => null,
                ]);
            }
        }
        return $out;
    }
}
