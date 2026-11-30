<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

use PhpParser\Node;
use PhpParser\Node\Expr;
use PhpParser\Node\Stmt;

/**
 * Walks the name-resolved statements of ONE symbol and records facts: every class / function /
 * constant name it uses (with the SACE edge kind of the use), and every call whose target is
 * statically known (`new X(..)`, `X::m(..)`, `$typed->m(..)`, `f(..)`, `X::CONST`).
 *
 * Receivers are typed only from declarations: parameter types, constructor-promoted and typed
 * properties of `$this`, and locals whose every assignment is `new SameClass(..)`. Anything else
 * is left untyped and never checked.
 */
final class CodeWalker
{
    /** @var list<array> */
    public array $facts = [];

    /** @param \Closure(string): ?ClassInfo $classInfo */
    public function __construct(private readonly \Closure $classInfo)
    {
    }

    /** @param list<Node> $nodes */
    public static function run(array $nodes, \Closure $classInfo): self
    {
        $w = new self($classInfo);
        $scope = ['vars' => [], 'this' => null, 'rebound' => false, 'class' => null, 'parent' => null];
        foreach ($nodes as $n) {
            $w->walk($n, $scope);
        }
        return $w;
    }

    /**
     * Walk `$nodes` (members of class `$host`, e.g. one method) with the scope they have inside
     * that class: `$this`, `self`, `static` and `parent` resolve as in the class body. The class's
     * own attributes, `extends` and `implements` are not walked.
     *
     * @param list<Node> $nodes
     */
    public static function runInClass(Stmt\ClassLike $host, array $nodes, \Closure $classInfo): self
    {
        $w = new self($classInfo);
        $scope = self::classScope($host);
        foreach ($nodes as $n) {
            $w->walk($n, $scope);
        }
        return $w;
    }

    /** Scope inside a class body: `$this` / `self` / `static` / `parent` (unknown in a trait). */
    private static function classScope(Stmt\ClassLike $node): array
    {
        $parent = $node instanceof Stmt\Class_ && $node->extends !== null ? $node->extends->toString() : null;
        $fqcn = isset($node->namespacedName) ? $node->namespacedName->toString() : null;
        $isTrait = $node instanceof Stmt\Trait_;
        return [
            'vars' => [], 'this' => $isTrait ? null : $fqcn, 'rebound' => false,
            'class' => $isTrait ? null : $fqcn, 'parent' => $isTrait ? null : $parent, 'trait' => $isTrait,
        ];
    }

    /**
     * Walk `$nodes` with an explicit class scope (rename, which knows a method's class only by
     * name).
     *
     * @param list<Node> $nodes
     */
    public static function runWithScope(array $nodes, ?string $class, ?string $parent, bool $trait, \Closure $classInfo): self
    {
        $w = new self($classInfo);
        $scope = ['vars' => [], 'this' => $trait ? null : $class, 'rebound' => false, 'class' => $trait ? null : $class, 'parent' => $trait ? null : $parent, 'trait' => $trait];
        foreach ($nodes as $n) {
            $w->walk($n, $scope);
        }
        return $w;
    }

    private function fact(string $type, Node $node, array $data): void
    {
        $data['type'] = $type;
        $data['node'] = $node;
        $this->facts[] = $data;
    }

    /**
     * `$soft`: a use that never autoloads the class (`X::class`, `instanceof X`, `catch (X)`,
     * `#[X]`), so a missing class there is not a runtime error.
     */
    private function classRef(Node\Name $name, string $edge, Node $at, bool $soft = false): void
    {
        $lower = $name->toLowerString();
        if (in_array($lower, ['self', 'static', 'parent'], true)) {
            return;
        }
        $this->fact('class_ref', $at, ['fqcn' => $name->toString(), 'edge' => $edge, 'soft' => $soft]);
    }

    private function typeRefs(?Node $type, Node $at): void
    {
        if ($type === null) {
            return;
        }
        if ($type instanceof Node\NullableType) {
            $this->typeRefs($type->type, $at);
        } elseif ($type instanceof Node\UnionType || $type instanceof Node\IntersectionType) {
            foreach ($type->types as $t) {
                $this->typeRefs($t, $at);
            }
        } elseif ($type instanceof Node\Name) {
            $this->classRef($type, 'TypeRef', $type);
        }
    }

    private function attrRefs(array $attrGroups, array $scope = []): void
    {
        $scope = $scope + ['vars' => [], 'this' => null, 'rebound' => false, 'class' => null, 'parent' => null];
        foreach ($attrGroups as $group) {
            foreach ($group->attrs as $attr) {
                $this->classRef($attr->name, 'References', $attr, true);
                foreach ($attr->args as $arg) {
                    $this->walk($arg, $scope);
                }
            }
        }
    }

    private function walk(Node $node, array $scope): void
    {
        if ($node instanceof Stmt\ClassLike) {
            $this->walkClass($node, $scope);
            return;
        }
        if ($node instanceof Node\FunctionLike) {
            $this->walkFunction($node, $scope);
            return;
        }
        if ($node instanceof Stmt\Property) {
            $this->attrRefs($node->attrGroups, $scope);
            $this->typeRefs($node->type, $node);
        } elseif ($node instanceof Stmt\ClassConst) {
            $this->attrRefs($node->attrGroups, $scope);
            $this->typeRefs($node->type, $node);
        } elseif ($node instanceof Stmt\TraitUse) {
            foreach ($node->traits as $t) {
                $this->classRef($t, 'TraitImpl', $t);
            }
        } elseif ($node instanceof Expr\New_) {
            if ($node->class instanceof Node\Name) {
                $fqcn = $this->special($node->class, $scope);
                if ($fqcn !== null) {
                    $this->classRef($node->class, 'Instantiates', $node);
                    $this->fact('new', $node, ['fqcn' => $fqcn, 'args' => $node->args, 'special' => $this->isSpecial($node->class)]);
                }
            } elseif ($node->class instanceof Stmt\Class_) {
                foreach ($node->args as $a) {
                    $this->walk($a, $scope);
                }
                $this->walkClass($node->class, $scope);
                return;
            }
        } elseif ($node instanceof Expr\StaticCall) {
            if ($node->class instanceof Node\Name && $node->name instanceof Node\Identifier) {
                $this->authorizationFact($node, $scope);
                $fqcn = $this->special($node->class, $scope);
                $this->classRef($node->class, 'Calls', $node);
                if ($fqcn !== null) {
                    $this->fact('static_call', $node, [
                        'fqcn' => $fqcn, 'method' => $node->name->toString(), 'args' => $node->args,
                        'special' => $this->isSpecial($node->class), 'rebound' => $scope['rebound'],
                        'parent_call' => $node->class->toLowerString() === 'parent',
                    ]);
                }
            }
        } elseif ($node instanceof Expr\ClassConstFetch) {
            if ($node->class instanceof Node\Name) {
                $isClassName = $node->name instanceof Node\Identifier && $node->name->toLowerString() === 'class';
                $this->classRef($node->class, 'References', $node, $isClassName);
                $fqcn = $this->special($node->class, $scope);
                if ($fqcn !== null && $node->name instanceof Node\Identifier && $node->name->toLowerString() !== 'class') {
                    $this->fact('class_const', $node, [
                        'fqcn' => $fqcn, 'name' => $node->name->toString(), 'special' => $this->isSpecial($node->class),
                        'late_static' => $node->class->toLowerString() === 'static',
                    ]);
                }
            }
        } elseif ($node instanceof Expr\StaticPropertyFetch || $node instanceof Expr\Instanceof_) {
            if ($node->class instanceof Node\Name) {
                $this->classRef($node->class, 'References', $node, $node instanceof Expr\Instanceof_);
            }
        } elseif ($node instanceof Stmt\Catch_) {
            foreach ($node->types as $t) {
                $this->classRef($t, 'References', $t, true);
            }
        } elseif ($node instanceof Expr\FuncCall) {
            if ($node->name instanceof Node\Name) {
                $this->fact('func_call', $node, [
                    'name' => $node->name->toString(),
                    'namespaced' => $node->name->getAttribute('namespacedName')?->toString(),
                    'qualified' => $node->name instanceof Node\Name\FullyQualified,
                    'args' => $node->args,
                ]);
            } elseif ($node->name instanceof Expr) {
                // `$action(..)`, `($this->action)(..)`, `(new Action)(..)`: runs `Action::__invoke`.
                [$fqcn, $via] = $this->invokeTarget($node->name, $scope);
                if ($fqcn !== null) {
                    $this->fact('invoke_call', $node, ['fqcn' => $fqcn, 'method' => '__invoke', 'args' => $node->args, 'via_prop' => $via]);
                }
            }
        } elseif ($node instanceof Expr\ConstFetch) {
            $lower = $node->name->toLowerString();
            if (!in_array($lower, ['true', 'false', 'null'], true)) {
                $this->fact('const_ref', $node, [
                    'name' => $node->name->toString(),
                    'namespaced' => $node->name->getAttribute('namespacedName')?->toString(),
                ]);
            }
        } elseif ($node instanceof Expr\MethodCall || $node instanceof Expr\NullsafeMethodCall) {
            if ($node->name instanceof Node\Identifier) {
                $this->authorizationFact($node, $scope);
                [$fqcn, $uncertain, $via] = $this->receiverType($node->var, $scope);
                if ($fqcn !== null) {
                    $this->fact('method_call', $node, [
                        'fqcn' => $fqcn, 'method' => $node->name->toString(), 'args' => $node->args,
                        'uncertain' => $uncertain, 'via_prop' => $via,
                    ]);
                }
            }
        }
        foreach ($node->getSubNodeNames() as $sub) {
            $child = $node->$sub;
            if ($child instanceof Node) {
                $this->walk($child, $scope);
            } elseif (is_array($child)) {
                foreach ($child as $c) {
                    if ($c instanceof Node) {
                        $this->walk($c, $scope);
                    }
                }
            }
        }
    }

    private function isSpecial(Node\Name $name): bool
    {
        return in_array($name->toLowerString(), ['self', 'static', 'parent'], true);
    }

    /** FQCN a class name denotes in `$scope` (`self` / `static` / `parent` resolved), or null. */
    private function special(Node\Name $name, array $scope): ?string
    {
        return match ($name->toLowerString()) {
            'self', 'static' => $scope['class'],
            'parent' => $scope['parent'],
            default => $name->toString(),
        };
    }

    private function walkClass(Stmt\ClassLike $node, array $scope): void
    {
        $this->attrRefs($node->attrGroups, $scope);
        if ($node instanceof Stmt\Class_) {
            if ($node->extends !== null) {
                $this->classRef($node->extends, 'Extends', $node->extends);
            }
            foreach ($node->implements as $i) {
                $this->classRef($i, 'Implements', $i);
            }
        } elseif ($node instanceof Stmt\Interface_) {
            foreach ($node->extends as $i) {
                $this->classRef($i, 'Extends', $i);
            }
        } elseif ($node instanceof Stmt\Enum_) {
            foreach ($node->implements as $i) {
                $this->classRef($i, 'Implements', $i);
            }
            if ($node->scalarType !== null) {
                $this->typeRefs($node->scalarType, $node);
            }
        }
        // Inside a trait, `$this`, `self`, `static` and `parent` all mean the (unknown) host class.
        $inner = self::classScope($node);
        foreach ($node->stmts as $stmt) {
            $this->walk($stmt, $inner);
        }
    }

    private function walkFunction(Node\FunctionLike $fn, array $scope): void
    {
        if ($fn instanceof Stmt\ClassMethod || $fn instanceof Stmt\Function_ || $fn instanceof Expr\Closure || $fn instanceof Expr\ArrowFunction) {
            $this->attrRefs($fn->attrGroups, $scope);
        }
        foreach ($fn->getParams() as $p) {
            $this->attrRefs($p->attrGroups, $scope);
            $this->typeRefs($p->type, $p);
            if ($p->default !== null) {
                $this->walk($p->default, $scope);
            }
        }
        $this->typeRefs($fn->getReturnType(), $fn);

        $inner = $scope;
        if ($fn instanceof Stmt\Function_) {
            $inner = ['vars' => [], 'this' => null, 'rebound' => false, 'class' => null, 'parent' => null];
        } elseif ($fn instanceof Stmt\ClassMethod) {
            $inner['vars'] = [];
            $inner['resolved'] = [];
            if ($fn->isStatic()) {
                $inner['this'] = null;
            }
        } elseif ($fn instanceof Expr\Closure) {
            $vars = [];
            $resolved = [];
            foreach ($fn->uses as $use) {
                if (is_string($use->var->name) && !$use->byRef) {
                    $vars[$use->var->name] = $scope['vars'][$use->var->name] ?? null;
                    $resolved[$use->var->name] = $scope['resolved'][$use->var->name] ?? null;
                }
            }
            $inner['vars'] = $vars;
            $inner['resolved'] = $resolved;
            // Laravel rebinds `$this` in macros and some callbacks: calls through it are not checked.
            $inner['rebound'] = true;
            if ($fn->static) {
                $inner['this'] = null;
            }
        } elseif ($fn instanceof Expr\ArrowFunction) {
            $inner['rebound'] = true;
            if ($fn->static) {
                $inner['this'] = null;
            }
        }
        $stmts = $fn instanceof Expr\ArrowFunction ? [new Stmt\Return_($fn->expr)] : ($fn->getStmts() ?? []);
        $inner['vars'] = self::inferLocals($fn, $stmts, $inner['vars'], $inner['resolved'] ?? [], $resolvedOut);
        // Container-resolved locals (`app(X::class)`): typed for `__invoke` edges only, never checked.
        $inner['resolved'] = $resolvedOut;
        foreach ($stmts as $s) {
            $this->walk($s, $inner);
        }
    }

    /**
     * Local variable => class, for variables whose only writes are typed parameters or
     * `new SameClass(..)`. Everything else maps to null (untyped).
     *
     * `$resolved` receives the same map where `app(X::class)` / `resolve(X::class)` /
     * `App::make(X::class)` also count as writes of `X` (`$inheritedResolved` seeds it).
     *
     * @param array<string, ?string> $inherited
     * @param array<string, ?string> $inheritedResolved
     * @param-out array<string, ?string> $resolved
     * @return array<string, ?string>
     */
    private static function inferLocals(Node\FunctionLike $fn, array $stmts, array $inherited, array $inheritedResolved = [], ?array &$resolved = null): array
    {
        $writes = [];
        foreach ($inherited as $name => $type) {
            $writes[$name][] = $type;
        }
        $cwrites = [];
        foreach ($inheritedResolved as $name => $type) {
            $cwrites[$name][] = $type;
        }
        foreach ($fn->getParams() as $p) {
            if ($p->var instanceof Expr\Variable && is_string($p->var->name)) {
                unset($writes[$p->var->name], $cwrites[$p->var->name]);
                $writes[$p->var->name][] = $cwrites[$p->var->name][] = $p->variadic || $p->byRef ? null : ClassInfo::singleClassType($p->type);
            }
        }
        $dynamic = false;
        $visit = static function (Node $n) use (&$visit, &$writes, &$cwrites, &$dynamic): void {
            if ($n instanceof Node\FunctionLike || $n instanceof Stmt\ClassLike) {
                if ($n instanceof Expr\Closure) {
                    foreach ($n->uses as $use) {
                        if ($use->byRef && is_string($use->var->name)) {
                            $writes[$use->var->name][] = $cwrites[$use->var->name][] = null;
                        }
                    }
                }
                return;
            }
            if ($n instanceof Expr\Variable && !is_string($n->name)) {
                $dynamic = true;
            }
            if ($n instanceof Expr\FuncCall && $n->name instanceof Node\Name
                && in_array($n->name->toLowerString(), ['extract', 'parse_str', 'get_defined_vars'], true)) {
                $dynamic = true;
            }
            $target = null;
            $type = null;
            $ctype = null;
            if ($n instanceof Expr\Assign) {
                $target = $n->var;
                if ($n->expr instanceof Expr\New_ && $n->expr->class instanceof Node\Name
                    && !in_array($n->expr->class->toLowerString(), ['self', 'static', 'parent'], true)) {
                    $type = $n->expr->class->toString();
                }
                $ctype = $type ?? self::containerClass($n->expr);
            } elseif ($n instanceof Expr\AssignRef || $n instanceof Expr\AssignOp) {
                $target = $n->var;
            } elseif ($n instanceof Stmt\Foreach_) {
                foreach ([$n->keyVar, $n->valueVar] as $v) {
                    foreach (self::varsIn($v) as $name) {
                        $writes[$name][] = $cwrites[$name][] = null;
                    }
                }
            } elseif ($n instanceof Stmt\Catch_ && $n->var !== null && is_string($n->var->name)) {
                $writes[$n->var->name][] = $cwrites[$n->var->name][] = null;
            } elseif ($n instanceof Stmt\Static_ || $n instanceof Stmt\Global_) {
                foreach (self::varsIn($n) as $name) {
                    $writes[$name][] = $cwrites[$name][] = null;
                }
            }
            if ($target !== null) {
                if ($target instanceof Expr\Variable && is_string($target->name)) {
                    $writes[$target->name][] = $type;
                    $cwrites[$target->name][] = $ctype;
                } else {
                    foreach (self::varsIn($target) as $name) {
                        $writes[$name][] = $cwrites[$name][] = null;
                    }
                }
            }
            foreach ($n->getSubNodeNames() as $sub) {
                $child = $n->$sub;
                if ($child instanceof Node) {
                    $visit($child);
                } elseif (is_array($child)) {
                    foreach ($child as $c) {
                        if ($c instanceof Node) {
                            $visit($c);
                        }
                    }
                }
            }
        };
        foreach ($stmts as $s) {
            $visit($s);
        }
        $collapse = static function (array $writes) use ($dynamic): array {
            $out = [];
            foreach ($writes as $name => $types) {
                $first = $types[0];
                $same = !$dynamic && $first !== null;
                foreach ($types as $t) {
                    if ($t === null || strcasecmp($t, (string) $first) !== 0) {
                        $same = false;
                        break;
                    }
                }
                $out[$name] = $same ? $first : null;
            }
            return $out;
        };
        $resolved = $collapse($cwrites);
        return $collapse($writes);
    }

    /**
     * Class a container lookup resolves: `app(X::class)`, `resolve(X::class)`,
     * `app()->make(X::class)`, `App::make(X::class)` (also `makeWith`). Null for anything else.
     */
    private static function containerClass(Expr $e): ?string
    {
        $arg = null;
        if ($e instanceof Expr\FuncCall && $e->name instanceof Node\Name
            && in_array($e->name->toLowerString(), ['app', 'resolve'], true)) {
            $arg = $e->args[0] ?? null;
        } elseif ($e instanceof Expr\MethodCall && $e->name instanceof Node\Identifier
            && in_array($e->name->toLowerString(), ['make', 'makewith'], true)
            && $e->var instanceof Expr\FuncCall && $e->var->name instanceof Node\Name
            && $e->var->name->toLowerString() === 'app' && $e->var->args === []) {
            $arg = $e->args[0] ?? null;
        } elseif ($e instanceof Expr\StaticCall && $e->class instanceof Node\Name && $e->name instanceof Node\Identifier
            && in_array($e->class->toLowerString(), ['app', 'illuminate\\support\\facades\\app'], true)
            && in_array($e->name->toLowerString(), ['make', 'makewith'], true)) {
            $arg = $e->args[0] ?? null;
        }
        if (!$arg instanceof Node\Arg || $arg->unpack || $arg->name !== null) {
            return null;
        }
        $v = $arg->value;
        if ($v instanceof Expr\ClassConstFetch && $v->class instanceof Node\Name && $v->name instanceof Node\Identifier
            && $v->name->toLowerString() === 'class'
            && !in_array($v->class->toLowerString(), ['self', 'static', 'parent'], true)) {
            return $v->class->toString();
        }
        return null;
    }

    /** @return list<string> */
    private static function varsIn(?Node $node): array
    {
        if ($node === null) {
            return [];
        }
        $out = [];
        foreach ((new \PhpParser\NodeFinder())->findInstanceOf([$node], Expr\Variable::class) as $v) {
            if (is_string($v->name)) {
                $out[] = $v->name;
            }
        }
        return $out;
    }

    /**
     * @return array{0: ?string, 1: bool, 2: ?array{0: string, 1: string}} receiver class, whether
     *   it is uncertain, and for `$this->prop` the class declaring `prop` plus the property name
     */
    private function receiverType(Expr $var, array $scope): array
    {
        if ($var instanceof Expr\Variable && $var->name === 'this') {
            return [$scope['this'], $scope['rebound'] || ($scope['trait'] ?? false), null];
        }
        if ($var instanceof Expr\Variable && is_string($var->name)) {
            return [$scope['vars'][$var->name] ?? null, false, null];
        }
        if ($var instanceof Expr\PropertyFetch && $var->var instanceof Expr\Variable && $var->var->name === 'this'
            && $var->name instanceof Node\Identifier && $scope['this'] !== null) {
            [$type, $owner] = $this->propertyType($scope['this'], $var->name->toString());
            return [$type, $scope['rebound'], $type !== null && $owner !== null ? [$owner, $var->name->toString()] : null];
        }
        if ($var instanceof Expr\New_ && $var->class instanceof Node\Name && !$this->isSpecial($var->class)) {
            return [$var->class->toString(), false, null];
        }
        return [null, false, null];
    }

    /**
     * Laravel authorization checks that dispatch to a policy: `->authorize()` / `->can()` /
     * `->cannot()` / `->cant()` on any receiver (controllers, users, route definitions),
     * `->authorizeForUser($user, ..)`, and `Gate::authorize / allows / denies / check / inspect`
     * (also after `Gate::forUser(..)`). Records an `ability` fact when the ability is a string
     * literal and the model class is static (`Model::class`, a typed variable or property, or
     * the first element of an argument array).
     */
    private function authorizationFact(Expr\MethodCall|Expr\NullsafeMethodCall|Expr\StaticCall $node, array $scope): void
    {
        $method = $node->name instanceof Node\Identifier ? $node->name->toLowerString() : '';
        $gateChecks = ['authorize', 'allows', 'denies', 'check', 'inspect'];
        $isGate = static fn (?Node $n) => $n instanceof Node\Name
            && in_array(ltrim($n->toLowerString(), '\\'), ['gate', 'illuminate\\support\\facades\\gate'], true);
        $at = null;
        if ($node instanceof Expr\StaticCall) {
            $at = $isGate($node->class) && in_array($method, $gateChecks, true) ? 0 : null;
        } elseif (in_array($method, ['authorize', 'can', 'cannot', 'cant'], true)) {
            $at = 0;
        } elseif ($method === 'authorizeforuser') {
            $at = 1;
        } elseif (in_array($method, $gateChecks, true) && $node->var instanceof Expr\StaticCall && $isGate($node->var->class)) {
            $at = 0;
        }
        if ($at === null) {
            return;
        }
        $ability = $node->args[$at] ?? null;
        $model = $node->args[$at + 1] ?? null;
        if (!$ability instanceof Node\Arg || !$ability->value instanceof Node\Scalar\String_
            || !$model instanceof Node\Arg || $model->unpack) {
            return;
        }
        $fqcn = $this->modelClass($model->value, $scope);
        if ($fqcn !== null) {
            $this->fact('ability', $node, ['ability' => $ability->value->value, 'model' => $fqcn]);
        }
    }

    /** Static class of an authorization argument (`X::class`, `'App\\X'`, typed `$x`, `[$x, ..]`), or null. */
    private function modelClass(Expr $e, array $scope): ?string
    {
        if ($e instanceof Expr\Array_) {
            $first = $e->items[0] ?? null;
            return $first !== null && $first->key === null && !$first->unpack ? $this->modelClass($first->value, $scope) : null;
        }
        if ($e instanceof Expr\ClassConstFetch) {
            return $e->class instanceof Node\Name && $e->name instanceof Node\Identifier && $e->name->toLowerString() === 'class'
                ? $this->special($e->class, $scope) : null;
        }
        if ($e instanceof Node\Scalar\String_) {
            $name = ltrim($e->value, '\\');
            return preg_match('/^[A-Za-z_][A-Za-z0-9_]*(\\\\[A-Za-z_][A-Za-z0-9_]*)+$/', $name) === 1 ? $name : null;
        }
        if ($e instanceof Expr\Variable && $e->name === 'this') {
            return null;
        }
        return $this->receiverType($e, $scope)[0];
    }

    /**
     * Class whose `__invoke` a call through an expression runs: a typed parameter or local, a
     * typed / promoted property of `$this`, `new X`, or a container lookup (`app(X::class)`, also
     * through a local). Same typing rules as `receiverType`, plus the container.
     *
     * @return array{0: ?string, 1: ?array{0: string, 1: string}} class, and for `($this->prop)(..)`
     *   the class declaring `prop` plus the property name
     */
    private function invokeTarget(Expr $callee, array $scope): array
    {
        if ($callee instanceof Expr\Variable && $callee->name === 'this') {
            return [null, null];
        }
        if ($callee instanceof Expr\Variable && is_string($callee->name)) {
            return [$scope['vars'][$callee->name] ?? $scope['resolved'][$callee->name] ?? null, null];
        }
        if (($resolved = self::containerClass($callee)) !== null) {
            return [$resolved, null];
        }
        [$fqcn, , $via] = $this->receiverType($callee, $scope);
        return [$fqcn, $via];
    }

    /** @return array{0: ?string, 1: ?string} property type and the class that declares it */
    private function propertyType(string $fqcn, string $prop): array
    {
        $seen = [];
        $queue = [$fqcn];
        while ($queue !== []) {
            $cls = array_shift($queue);
            if (isset($seen[strtolower($cls)])) {
                continue;
            }
            $seen[strtolower($cls)] = true;
            $info = ($this->classInfo)($cls);
            if ($info === null) {
                return [null, null];
            }
            if (array_key_exists($prop, $info->properties)) {
                return [$info->properties[$prop], $info->fqcn];
            }
            foreach ($info->traits as $t) {
                $queue[] = $t;
            }
            if ($info->parent !== null) {
                $queue[] = $info->parent;
            }
        }
        return [null, null];
    }
}
