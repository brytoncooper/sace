<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

use PhpParser\Node;
use PhpParser\Node\Expr;
use PhpParser\Node\Stmt;

/**
 * Static Laravel route table of one symbol: `Route::get/post/...` (or `$router->...`), `match`,
 * `any`, `view`, `redirect`, `resource` / `apiResource` / `resources` / `apiResources` /
 * `singleton` (with `only` / `except` / `parameters`), and nested `prefix` / `name` /
 * `controller` / `group` (closure and legacy array form). Middleware does not change the table.
 *
 * Any file can register routes: statements of a routes file, a service provider's `boot()`,
 * the `then:` / `using:` closure of `bootstrap/app.php`'s `withRouting(...)`, a domain module's
 * `routes.php`. Calls are found in statement lists, method and function bodies, and closures
 * passed to any call.
 *
 * The same walk also yields prefix rules: `->group(<file>)`, `loadRoutesFrom(<file>)`,
 * `require <file>` inside a group, and `withRouting(web:, api:, apiPrefix:)` each say "routes in
 * <file> get <prefix> and <name prefix>" (see `RoutePrefixes`).
 *
 * Every route is `{method, uri, action, class, class_method, name, node, method_node}`; `class`
 * is the controller class name as written (FQCN after name resolution, or the string of `'C@m'`),
 * and `method_node` the string literal naming the controller method, when there is one.
 */
final class Routes
{
    private const VERBS = ['get' => ['GET'], 'post' => ['POST'], 'put' => ['PUT'], 'patch' => ['PATCH'], 'delete' => ['DELETE'], 'options' => ['OPTIONS'], 'any' => ['ANY']];
    private const RESOURCE_ACTIONS = [
        'index' => ['GET', ''], 'create' => ['GET', '/create'], 'store' => ['POST', ''],
        'show' => ['GET', '/{p}'], 'edit' => ['GET', '/{p}/edit'], 'update' => ['PUT|PATCH', '/{p}'],
        'destroy' => ['DELETE', '/{p}'],
    ];

    /** @var list<array> */
    private array $routes = [];
    /** @var list<array{pattern: string, prefix: string, name: string}> */
    private array $rules = [];

    /** @param string $app Laravel app root of `$path` (`apps/api/`, '' for the repo root), see `RoutePrefixes::appRoots` */
    private function __construct(private readonly string $path, private readonly string $app = '')
    {
    }

    /**
     * Default URI prefix of a file no prefix rule matches: `<app>routes/api.php` => `api`
     * (`SACE_PHP_API_PREFIX` overrides it), anything else => ''. `$app` is the Laravel app root
     * the file belongs to (`apps/api/` in a monorepo, '' for the repo root).
     */
    public static function filePrefix(string $path, string $app = ''): string
    {
        return $path === $app . 'routes/api.php' ? self::apiPrefix() : '';
    }

    public static function apiPrefix(): string
    {
        $env = getenv('SACE_PHP_API_PREFIX');
        return $env !== false ? trim($env, '/') : 'api';
    }

    /** @param list<Node> $nodes @return list<array> */
    public static function extract(array $nodes, string $prefix, string $name = '', string $path = ''): array
    {
        $r = new self($path);
        $r->stmts($nodes, self::ctx($prefix, $name));
        return $r->routes;
    }

    /**
     * Prefix rules registered by `$nodes` of file `$path`, relative to that file's own prefix.
     * `base_path()` / `app_path()` resolve against `$app`, the Laravel app root of the file.
     *
     * @param list<Node> $nodes
     * @return list<array{pattern: string, prefix: string, name: string}>
     */
    public static function rules(array $nodes, string $path, string $app = ''): array
    {
        $r = new self($path, $app);
        $r->stmts($nodes, self::ctx('', ''));
        return $r->rules;
    }

    private static function ctx(string $prefix, string $name): array
    {
        return ['prefix' => $prefix, 'name' => $name, 'controller' => null, 'namespace' => null, 'vars' => []];
    }

    /** Canonical contract surface lines for a route table. */
    public static function surface(array $routes): string
    {
        $lines = [];
        foreach ($routes as $route) {
            $line = $route['method'] . ' ' . $route['uri'] . ' -> ' . $route['action'];
            if ($route['name'] !== null && $route['name'] !== '') {
                $line .= ' [' . $route['name'] . ']';
            }
            $lines[$line] = true;
        }
        $lines = array_keys($lines);
        sort($lines, SORT_STRING);
        return implode("\n", $lines);
    }

    private function stmts(array $stmts, array $ctx): void
    {
        foreach ($stmts as $s) {
            if ($s instanceof Stmt\Expression) {
                $this->expr($s->expr, $ctx);
            } elseif ($s instanceof Stmt\Return_ && $s->expr !== null) {
                $this->expr($s->expr, $ctx);
            } elseif ($s instanceof Stmt\If_) {
                $this->stmts($s->stmts, $ctx);
                foreach ($s->elseifs as $e) {
                    $this->stmts($e->stmts, $ctx);
                }
                if ($s->else !== null) {
                    $this->stmts($s->else->stmts, $ctx);
                }
            } elseif ($s instanceof Stmt\Foreach_) {
                $inner = $ctx;
                if ($s->valueVar instanceof Expr\Variable && is_string($s->valueVar->name) && ($glob = $this->globOf($s->expr)) !== null) {
                    $inner['vars'][$s->valueVar->name] = $glob;
                }
                $this->stmts($s->stmts, $inner);
            } elseif ($s instanceof Stmt\Block || $s instanceof Stmt\TryCatch) {
                $this->stmts($s->stmts, $ctx);
            } elseif ($s instanceof Stmt\ClassMethod || $s instanceof Stmt\Function_) {
                $this->stmts($s->stmts ?? [], $ctx);
            } elseif ($s instanceof Stmt\ClassLike) {
                foreach ($s->stmts as $member) {
                    if ($member instanceof Stmt\ClassMethod) {
                        $this->stmts($member->stmts ?? [], $ctx);
                    }
                }
            } elseif ($s instanceof Stmt\Namespace_) {
                $this->stmts($s->stmts, $ctx);
            }
        }
    }

    private static function isRouteFacade(Node $class): bool
    {
        if (!$class instanceof Node\Name) {
            return false;
        }
        $name = ltrim($class->toString(), '\\');
        return $name === 'Route' || strcasecmp($name, 'Illuminate\\Support\\Facades\\Route') === 0;
    }

    private function expr(Expr $expr, array $ctx): void
    {
        if ($expr instanceof Expr\Assign) {
            $this->expr($expr->expr, $ctx);
            return;
        }
        if ($expr instanceof Expr\Include_) {
            $this->rule($expr->expr, $ctx);
            return;
        }
        // Flatten `Route::a(..)->b(..)->c(..)` (or `$router->a(..)->b(..)`) into [a, b, c].
        $chain = [];
        $e = $expr;
        while ($e instanceof Expr\MethodCall && $e->name instanceof Node\Identifier) {
            array_unshift($chain, $e);
            $e = $e->var;
        }
        $facade = $e instanceof Expr\StaticCall && self::isRouteFacade($e->class) && $e->name instanceof Node\Identifier;
        $router = $e instanceof Expr\Variable && $e->name === 'router' && $chain !== [];
        if (!$facade && !$router) {
            $this->calls($expr, $ctx);
            return;
        }
        if ($facade) {
            array_unshift($chain, $e);
        }

        $group = $ctx;
        $pending = null; // routes registered by this chain, modified by trailing calls
        foreach ($chain as $call) {
            $m = strtolower($call->name->toString());
            $args = array_values(array_filter($call->args, static fn ($a) => $a instanceof Node\Arg));
            if ($pending !== null) {
                $this->modify($pending, $m, $args, $group);
                continue;
            }
            switch ($m) {
                case 'prefix':
                    $group['prefix'] = self::joinUri($group['prefix'], self::str($args[0] ?? null) ?? '');
                    break;
                case 'name':
                case 'as':
                    $group['name'] .= self::str($args[0] ?? null) ?? '';
                    break;
                case 'controller':
                    $group['controller'] = self::className($args[0] ?? null) ?? $group['controller'];
                    break;
                case 'namespace':
                    $ns = self::str($args[0] ?? null);
                    if ($ns !== null) {
                        $group['namespace'] = self::joinNs($group['namespace'], $ns);
                    }
                    break;
                case 'group':
                    $this->group($args, $group);
                    return;
                default:
                    $pending = $this->register($m, $args, $group, $call);
                    if ($pending === null) {
                        // middleware(), where(), domain(), scopeBindings(), ...: no table change.
                        break;
                    }
            }
        }
        if ($pending !== null) {
            foreach ($pending['routes'] as $route) {
                $this->routes[] = $route;
            }
        }
    }

    /**
     * A call that is not a route chain: look for `withRouting(...)` / `loadRoutesFrom(...)` and
     * walk every closure argument (`$this->routes(fn)`, `withRouting(then: fn)`, `Event::listen`...).
     */
    private function calls(Expr $expr, array $ctx): void
    {
        $e = $expr;
        while ($e instanceof Expr\CallLike) {
            $name = ($e instanceof Expr\MethodCall || $e instanceof Expr\NullsafeMethodCall || $e instanceof Expr\StaticCall)
                && $e->name instanceof Node\Identifier ? $e->name->toLowerString() : null;
            $args = $e->isFirstClassCallable() ? [] : $e->getArgs();
            if ($name === 'withrouting') {
                $this->withRouting($args, $ctx);
            } elseif ($name === 'loadroutesfrom' && isset($args[0])) {
                $this->rule($args[0]->value, $ctx);
            }
            foreach ($args as $a) {
                if ($a->value instanceof Expr\Closure) {
                    $this->stmts($a->value->stmts, $ctx);
                } elseif ($a->value instanceof Expr\ArrowFunction) {
                    $this->expr($a->value->expr, $ctx);
                } elseif ($a->value instanceof Expr\CallLike) {
                    $this->calls($a->value, $ctx);
                }
            }
            $e = $e instanceof Expr\MethodCall || $e instanceof Expr\NullsafeMethodCall ? $e->var : null;
        }
    }

    /** `withRouting(web: f, api: f|[f, ..], apiPrefix: 'api', then: fn, using: fn)` (Laravel 11+). */
    private function withRouting(array $args, array $ctx): void
    {
        $named = [];
        foreach ($args as $a) {
            if ($a->name !== null) {
                $named[$a->name->toString()] = $a->value;
            }
        }
        $apiPrefix = isset($named['apiPrefix']) ? (self::str($named['apiPrefix']) ?? self::apiPrefix()) : self::apiPrefix();
        foreach (['web' => '', 'api' => $apiPrefix] as $key => $prefix) {
            if (!isset($named[$key])) {
                continue;
            }
            $values = $named[$key] instanceof Expr\Array_ ? array_map(static fn ($i) => $i?->value, $named[$key]->items) : [$named[$key]];
            foreach ($values as $v) {
                if ($v instanceof Expr) {
                    $inner = $ctx;
                    $inner['prefix'] = self::joinUri($ctx['prefix'], $prefix);
                    $this->rule($v, $inner);
                }
            }
        }
    }

    /** Record "routes in the file `$pathExpr` names get the prefix and name prefix of `$ctx`". */
    private function rule(Expr $pathExpr, array $ctx): void
    {
        $pattern = $this->pathOf($pathExpr, $ctx);
        if ($pattern === null || !str_ends_with($pattern, '.php')) {
            return;
        }
        $this->rules[] = ['pattern' => $pattern, 'prefix' => trim($ctx['prefix'], '/'), 'name' => $ctx['name']];
    }

    /** Repo-relative path (or glob pattern) a path expression denotes, from this file's location. */
    private function pathOf(Expr $e, array $ctx): ?string
    {
        if ($e instanceof Expr\Variable && is_string($e->name)) {
            return $ctx['vars'][$e->name] ?? null;
        }
        $s = $this->evalPath($e);
        if ($s === null) {
            return null;
        }
        return self::normalizePath(str_starts_with($s, '/') ? $s : '/' . $s);
    }

    /** `glob(<path>)` (optionally `?: []`) as a pattern. */
    private function globOf(Expr $e): ?string
    {
        if ($e instanceof Expr\BinaryOp\Coalesce || $e instanceof Expr\Ternary) {
            $e = $e instanceof Expr\Ternary ? ($e->if === null ? $e->cond : null) : $e->left;
        }
        if ($e instanceof Expr\FuncCall && $e->name instanceof Node\Name && $e->name->getLast() === 'glob'
            && isset($e->args[0]) && $e->args[0] instanceof Node\Arg) {
            return $this->pathOf($e->args[0]->value, ['vars' => []]);
        }
        return null;
    }

    /**
     * String value of a path expression, with `/` standing for the repo root: string literals,
     * `.` concatenation, `__DIR__`, `dirname(..[, n])`, `base_path(..)`, `app_path(..)`.
     * `base_path()` is the Laravel app root of this file (`/apps/api` in a monorepo), not the repo root.
     */
    private function evalPath(Expr $e): ?string
    {
        if ($e instanceof Node\Scalar\String_) {
            return $e->value;
        }
        if ($e instanceof Expr\BinaryOp\Concat) {
            $l = $this->evalPath($e->left);
            $r = $this->evalPath($e->right);
            return $l === null || $r === null ? null : $l . $r;
        }
        if ($e instanceof Node\Scalar\MagicConst\Dir) {
            $dir = dirname($this->path);
            return $dir === '.' || $dir === '' ? '/' : '/' . $dir;
        }
        if ($e instanceof Expr\FuncCall && $e->name instanceof Node\Name) {
            $fn = strtolower($e->name->getLast());
            $arg = isset($e->args[0]) && $e->args[0] instanceof Node\Arg ? $this->evalPath($e->args[0]->value) : '';
            if ($arg === null) {
                return null;
            }
            $sub = static fn (string $base, string $a) => $base . ($a === '' ? '' : '/' . ltrim($a, '/'));
            $appBase = $this->app === '' ? '' : '/' . trim($this->app, '/');
            switch ($fn) {
                case 'base_path':
                    return $sub($appBase, $arg) === '' ? '/' : $sub($appBase, $arg);
                case 'app_path':
                    return $sub($appBase . '/app', $arg);
                case 'dirname':
                    $levels = isset($e->args[1]) && $e->args[1] instanceof Node\Arg && $e->args[1]->value instanceof Node\Scalar\Int_ ? $e->args[1]->value->value : 1;
                    $p = $arg;
                    for ($i = 0; $i < $levels; $i++) {
                        $p = dirname($p);
                    }
                    return $p === '.' ? '/' : $p;
                case 'realpath':
                    return $arg;
            }
        }
        return null;
    }

    private static function normalizePath(string $path): string
    {
        $out = [];
        foreach (explode('/', $path) as $seg) {
            if ($seg === '' || $seg === '.') {
                continue;
            }
            if ($seg === '..') {
                array_pop($out);
                continue;
            }
            $out[] = $seg;
        }
        return implode('/', $out);
    }

    private function group(array $args, array $ctx): void
    {
        $body = null;
        foreach ($args as $a) {
            if ($a->value instanceof Expr\Array_ && $a->value->items !== [] && $a->value->items[0]?->key === null) {
                // `->group([base_path('a.php'), base_path('b.php')])`
                foreach ($a->value->items as $item) {
                    if ($item !== null) {
                        $this->rule($item->value, $ctx);
                    }
                }
            } elseif ($a->value instanceof Expr\Array_) {
                foreach ($a->value->items as $item) {
                    if ($item === null || !$item->key instanceof Node\Scalar\String_) {
                        continue;
                    }
                    $key = $item->key->value;
                    if ($key === 'prefix') {
                        $ctx['prefix'] = self::joinUri($ctx['prefix'], self::str($item) ?? '');
                    } elseif ($key === 'as') {
                        $ctx['name'] .= self::str($item) ?? '';
                    } elseif ($key === 'namespace' && ($ns = self::str($item)) !== null) {
                        $ctx['namespace'] = self::joinNs($ctx['namespace'], $ns);
                    } elseif ($key === 'controller') {
                        $ctx['controller'] = self::className($item) ?? $ctx['controller'];
                    }
                }
            } elseif ($a->value instanceof Expr\Closure) {
                $body = $a->value->stmts;
            } elseif ($a->value instanceof Expr\ArrowFunction) {
                $body = [new Stmt\Expression($a->value->expr)];
            } else {
                // `->group(base_path('routes/x.php'))`, `->group(__DIR__.'/routes.php')`, `->group($file)`
                $this->rule($a->value, $ctx);
            }
        }
        if ($body !== null) {
            $this->stmts($body, $ctx);
        }
    }

    /** @return ?array{kind: string, routes: list<array>, resource?: array} */
    private function register(string $m, array $args, array $ctx, Node $at): ?array
    {
        if (isset(self::VERBS[$m]) || $m === 'match') {
            $methods = self::VERBS[$m] ?? self::strList($args[0] ?? null);
            if ($m === 'match') {
                array_shift($args);
            }
            $uri = self::str($args[0] ?? null);
            if ($uri === null) {
                return null;
            }
            $action = self::action($args[1] ?? null, $ctx);
            $routes = [];
            foreach ($methods as $method) {
                $routes[] = self::route(strtoupper($method), self::joinUri($ctx['prefix'], $uri), $action, null, $at);
            }
            return ['kind' => 'route', 'routes' => $routes, 'group' => $ctx];
        }
        if ($m === 'view' || $m === 'redirect' || $m === 'permanentredirect' || $m === 'fallback') {
            $uri = $m === 'fallback' ? '{fallbackPlaceholder}' : self::str($args[0] ?? null);
            if ($uri === null) {
                return null;
            }
            $action = match ($m) {
                'view' => ['action' => 'view:' . (self::str($args[1] ?? null) ?? '?'), 'class' => null, 'class_method' => null],
                'fallback' => self::action($args[0] ?? null, $ctx),
                default => ['action' => 'redirect:' . (self::str($args[1] ?? null) ?? '?'), 'class' => null, 'class_method' => null],
            };
            $method = $m === 'view' || $m === 'fallback' ? 'GET' : 'ANY';
            return ['kind' => 'route', 'routes' => [self::route($method, self::joinUri($ctx['prefix'], $uri), $action, null, $at)], 'group' => $ctx];
        }
        if (in_array($m, ['resource', 'apiresource', 'singleton', 'apisingleton'], true)) {
            $name = self::str($args[0] ?? null);
            $class = self::className($args[1] ?? null, $ctx);
            if ($name === null || $class === null) {
                return null;
            }
            $res = ['type' => $m, 'name' => $name, 'class' => $class, 'only' => null, 'except' => [], 'params' => [], 'ctx' => $ctx, 'at' => $at];
            return ['kind' => 'resource', 'resource' => $res, 'routes' => self::expandResource($res), 'group' => $ctx];
        }
        if ($m === 'resources' || $m === 'apiresources') {
            $routes = [];
            $arr = $args[0]->value ?? null;
            if ($arr instanceof Expr\Array_) {
                foreach ($arr->items as $item) {
                    $name = $item?->key instanceof Node\Scalar\String_ ? $item->key->value : null;
                    $class = self::className($item, $ctx);
                    if ($name !== null && $class !== null) {
                        $res = ['type' => $m === 'resources' ? 'resource' : 'apiresource', 'name' => $name, 'class' => $class, 'only' => null, 'except' => [], 'params' => [], 'ctx' => $ctx, 'at' => $at];
                        array_push($routes, ...self::expandResource($res));
                    }
                }
            }
            return ['kind' => 'route', 'routes' => $routes, 'group' => $ctx];
        }
        return null;
    }

    private function modify(array &$pending, string $m, array $args, array $ctx): void
    {
        if ($pending['kind'] === 'resource') {
            $res = &$pending['resource'];
            if ($m === 'only') {
                $res['only'] = self::strList($args[0] ?? null);
            } elseif ($m === 'except') {
                $res['except'] = self::strList($args[0] ?? null);
            } elseif ($m === 'parameters' && ($args[0]->value ?? null) instanceof Expr\Array_) {
                foreach ($args[0]->value->items as $item) {
                    if ($item?->key instanceof Node\Scalar\String_ && ($v = self::str($item)) !== null) {
                        $res['params'][$item->key->value] = $v;
                    }
                }
            } elseif ($m === 'parameter' && ($k = self::str($args[0] ?? null)) !== null && ($v = self::str($args[1] ?? null)) !== null) {
                $res['params'][$k] = $v;
            }
            $pending['routes'] = self::expandResource($res);
            unset($res);
            return;
        }
        if ($m === 'name' && ($n = self::str($args[0] ?? null)) !== null) {
            foreach ($pending['routes'] as &$route) {
                $route['name'] = $pending['group']['name'] . $n;
            }
            unset($route);
        }
    }

    private static function expandResource(array $res): array
    {
        $type = $res['type'];
        $ctx = $res['ctx'];
        $segments = explode('.', $res['name']);
        $uri = '';
        $last = count($segments) - 1;
        foreach ($segments as $i => $seg) {
            $uri .= '/' . $seg;
            if ($i < $last) {
                $uri .= '/{' . ($res['params'][$seg] ?? self::singular($seg)) . '}';
            }
        }
        $param = $res['params'][$segments[$last]] ?? self::singular($segments[$last]);
        $singleton = $type === 'singleton' || $type === 'apisingleton';
        $actions = match ($type) {
            'resource' => ['index', 'create', 'store', 'show', 'edit', 'update', 'destroy'],
            'apiresource' => ['index', 'store', 'show', 'update', 'destroy'],
            'singleton' => ['show', 'edit', 'update'],
            default => ['show', 'update'],
        };
        if ($res['only'] !== null) {
            $actions = array_values(array_intersect($actions, $res['only']));
        }
        $actions = array_values(array_diff($actions, $res['except']));
        $routes = [];
        foreach ($actions as $action) {
            [$methods, $suffix] = self::RESOURCE_ACTIONS[$action];
            $suffix = $singleton ? str_replace('/{p}', '', $suffix) : str_replace('{p}', '{' . $param . '}', $suffix);
            foreach (explode('|', $methods) as $method) {
                $routes[] = self::route(
                    $method,
                    self::joinUri($ctx['prefix'], $uri . $suffix),
                    ['action' => $res['class'] . '@' . $action, 'class' => $res['class'], 'class_method' => $action],
                    $ctx['name'] . $res['name'] . '.' . $action,
                    $res['at'],
                );
            }
        }
        return $routes;
    }

    private static function route(string $method, string $uri, array $action, ?string $name, Node $at): array
    {
        return [
            'method' => $method, 'uri' => $uri, 'action' => $action['action'], 'class' => $action['class'],
            'class_method' => $action['class_method'], 'name' => $name, 'node' => $at,
            'method_node' => $action['method_node'] ?? null,
        ];
    }

    /** @return array{action: string, class: ?string, class_method: ?string} */
    private static function action(?Node $arg, array $ctx): array
    {
        $v = $arg instanceof Node\Arg || $arg instanceof Node\ArrayItem ? $arg->value : $arg;
        if ($v instanceof Expr\Array_ && count($v->items) === 2) {
            $class = self::className($v->items[0], $ctx);
            $method = self::str($v->items[1]);
            if ($class !== null && $method !== null) {
                return ['action' => $class . '@' . $method, 'class' => $class, 'class_method' => $method, 'method_node' => $v->items[1]->value];
            }
        }
        if ($v instanceof Expr\Array_) {
            foreach ($v->items as $item) {
                if ($item?->key instanceof Node\Scalar\String_ && $item->key->value === 'uses') {
                    return self::action($item->value, $ctx);
                }
            }
        }
        if ($v instanceof Expr\ClassConstFetch) {
            $class = self::className($v, $ctx);
            if ($class !== null) {
                return ['action' => $class . '@__invoke', 'class' => $class, 'class_method' => '__invoke'];
            }
        }
        if ($v instanceof Node\Scalar\String_) {
            $s = $v->value;
            if (str_contains($s, '@')) {
                [$c, $method] = explode('@', $s, 2);
                $class = $ctx['namespace'] !== null && !str_starts_with($c, '\\') ? self::joinNs($ctx['namespace'], $c) : ltrim($c, '\\');
                return ['action' => $class . '@' . $method, 'class' => $class, 'class_method' => $method];
            }
            if ($ctx['controller'] !== null) {
                return ['action' => $ctx['controller'] . '@' . $s, 'class' => $ctx['controller'], 'class_method' => $s, 'method_node' => $v];
            }
            return ['action' => $s, 'class' => null, 'class_method' => null];
        }
        if ($v instanceof Expr\Closure || $v instanceof Expr\ArrowFunction) {
            return ['action' => 'Closure', 'class' => null, 'class_method' => null];
        }
        return ['action' => '?', 'class' => null, 'class_method' => null];
    }

    private static function className(?Node $arg, array $ctx = []): ?string
    {
        $v = $arg instanceof Node\Arg || $arg instanceof Node\ArrayItem ? $arg->value : $arg;
        if ($v instanceof Expr\ClassConstFetch && $v->class instanceof Node\Name && $v->name instanceof Node\Identifier
            && $v->name->toLowerString() === 'class') {
            return ltrim($v->class->toString(), '\\');
        }
        if ($v instanceof Node\Scalar\String_) {
            $s = $v->value;
            if (($ctx['namespace'] ?? null) !== null && !str_starts_with($s, '\\')) {
                return self::joinNs($ctx['namespace'], $s);
            }
            return ltrim($s, '\\');
        }
        return null;
    }

    private static function str(?Node $arg): ?string
    {
        $v = $arg instanceof Node\Arg || $arg instanceof Node\ArrayItem ? $arg->value : $arg;
        return $v instanceof Node\Scalar\String_ ? $v->value : null;
    }

    /** @return list<string> */
    private static function strList(?Node $arg): array
    {
        $v = $arg instanceof Node\Arg ? $arg->value : $arg;
        if ($v instanceof Node\Scalar\String_) {
            return [$v->value];
        }
        $out = [];
        if ($v instanceof Expr\Array_) {
            foreach ($v->items as $item) {
                if (($s = self::str($item)) !== null) {
                    $out[] = $s;
                }
            }
        }
        return $out;
    }

    public static function joinUri(string $prefix, string $uri): string
    {
        $parts = array_filter([trim($prefix, '/'), trim($uri, '/')], static fn ($p) => $p !== '');
        return '/' . implode('/', $parts);
    }

    private static function joinNs(?string $base, string $ns): string
    {
        if (str_starts_with($ns, '\\') || $base === null || $base === '') {
            return trim($ns, '\\');
        }
        return trim($base, '\\') . '\\' . trim($ns, '\\');
    }

    /** Laravel's resource parameter name: the singular of the last URI segment. */
    public static function singular(string $word): string
    {
        $irregular = ['people' => 'person', 'children' => 'child', 'men' => 'man', 'women' => 'woman', 'mice' => 'mouse', 'data' => 'datum', 'media' => 'medium'];
        $lower = strtolower($word);
        if (isset($irregular[$lower])) {
            return $irregular[$lower];
        }
        if (preg_match('/[^aeiou]ies$/i', $word)) {
            return substr($word, 0, -3) . 'y';
        }
        if (preg_match('/(ss|sh|ch|x|z)es$/i', $word)) {
            return substr($word, 0, -2);
        }
        if (preg_match('/[^s]s$/i', $word)) {
            return substr($word, 0, -1);
        }
        return str_replace('-', '_', $word);
    }
}
