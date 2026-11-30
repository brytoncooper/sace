<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

use PhpParser\Node;
use PhpParser\Node\Stmt;

/** What validation needs to know about one project class-like (built from a name-resolved AST). */
final class ClassInfo
{
    public string $kind = 'class';
    public string $fqcn = '';
    public ?string $parent = null;
    /** @var list<string> */
    public array $interfaces = [];
    /** @var list<string> */
    public array $traits = [];
    /** @var array<string, array{name: string, static: bool, visibility: string, params: list<array{name: string, required: bool, variadic: bool}>, dynamic_args: bool, abstract: bool}> lower-case name => method */
    public array $methods = [];
    /** @var array<string, true> class constants and enum cases (case-sensitive) */
    public array $constants = [];
    /** @var array<string, ?string> property => single class type (FQCN) or null */
    public array $properties = [];
    /** @var array<string, true> properties declared by promoted constructor parameters */
    public array $promoted = [];
    public bool $magicCall = false;
    public bool $magicCallStatic = false;
    public bool $magicGet = false;
    /** `@method` / `@mixin` / `@property` PHPDoc: members exist that the AST does not show. */
    public bool $docMagic = false;
    public bool $abstract = false;
    public bool $final = false;

    public static function fromNode(Stmt\ClassLike $node, string $fqcn): self
    {
        $info = new self();
        $info->fqcn = ltrim($fqcn, '\\');
        $info->kind = match (true) {
            $node instanceof Stmt\Interface_ => 'interface',
            $node instanceof Stmt\Trait_ => 'trait',
            $node instanceof Stmt\Enum_ => 'enum',
            default => 'class',
        };
        if ($node instanceof Stmt\Class_) {
            $info->parent = $node->extends?->toString();
            $info->interfaces = array_map(static fn ($n) => $n->toString(), $node->implements);
            $info->abstract = $node->isAbstract();
            $info->final = $node->isFinal();
        } elseif ($node instanceof Stmt\Interface_) {
            $info->interfaces = array_map(static fn ($n) => $n->toString(), $node->extends);
        } elseif ($node instanceof Stmt\Enum_) {
            $info->interfaces = array_map(static fn ($n) => $n->toString(), $node->implements);
            foreach (['cases', 'from', 'tryfrom'] as $builtin) {
                $info->methods[$builtin] = [
                    'name' => $builtin, 'static' => true, 'visibility' => 'public', 'abstract' => false,
                    'params' => $builtin === 'cases' ? [] : [['name' => 'value', 'required' => true, 'variadic' => false]],
                    'dynamic_args' => false,
                ];
            }
        }
        $doc = $node->getDocComment()?->getText() ?? '';
        if (preg_match('/@(method|mixin|property(-read|-write)?)\b/', $doc)) {
            $info->docMagic = true;
        }
        foreach ($node->stmts as $stmt) {
            if ($stmt instanceof Stmt\TraitUse) {
                foreach ($stmt->traits as $t) {
                    $info->traits[] = $t->toString();
                }
                if ($stmt->adaptations !== []) {
                    // `insteadof` / `as` aliases rename trait methods: treat members as unknown.
                    $info->docMagic = true;
                }
            } elseif ($stmt instanceof Stmt\ClassMethod) {
                $lower = $stmt->name->toLowerString();
                $info->methods[$lower] = self::methodOf($stmt);
                if ($lower === '__call') {
                    $info->magicCall = true;
                } elseif ($lower === '__callstatic') {
                    $info->magicCallStatic = true;
                } elseif ($lower === '__get') {
                    $info->magicGet = true;
                } elseif ($lower === '__construct') {
                    foreach ($stmt->params as $p) {
                        if ($p->flags !== 0 && $p->var instanceof Node\Expr\Variable && is_string($p->var->name)) {
                            $info->properties[$p->var->name] = self::singleClassType($p->type);
                            $info->promoted[$p->var->name] = true;
                        }
                    }
                }
            } elseif ($stmt instanceof Stmt\ClassConst) {
                foreach ($stmt->consts as $c) {
                    $info->constants[$c->name->toString()] = true;
                }
            } elseif ($stmt instanceof Stmt\EnumCase) {
                $info->constants[$stmt->name->toString()] = true;
            } elseif ($stmt instanceof Stmt\Property) {
                foreach ($stmt->props as $p) {
                    $info->properties[$p->name->toString()] = self::singleClassType($stmt->type);
                }
            }
        }
        return $info;
    }

    public static function methodOf(Stmt\ClassMethod|Stmt\Function_ $fn): array
    {
        $params = [];
        foreach ($fn->params as $p) {
            $params[] = [
                'name' => $p->var instanceof Node\Expr\Variable && is_string($p->var->name) ? $p->var->name : '',
                'required' => $p->default === null && !$p->variadic,
                'variadic' => $p->variadic,
            ];
        }
        $dynamic = false;
        $finder = new \PhpParser\NodeFinder();
        $calls = $finder->find($fn->stmts ?? [], static fn (Node $n) => $n instanceof Node\Expr\FuncCall
            && $n->name instanceof Node\Name
            && in_array(strtolower($n->name->getLast()), ['func_get_args', 'func_get_arg', 'func_num_args'], true));
        if ($calls !== []) {
            $dynamic = true;
        }
        $visibility = 'public';
        $static = false;
        $abstract = false;
        if ($fn instanceof Stmt\ClassMethod) {
            $visibility = $fn->isPrivate() ? 'private' : ($fn->isProtected() ? 'protected' : 'public');
            $static = $fn->isStatic();
            $abstract = $fn->isAbstract();
        }
        return [
            'name' => $fn->name->toString(), 'static' => $static, 'visibility' => $visibility,
            'params' => $params, 'dynamic_args' => $dynamic, 'abstract' => $abstract,
        ];
    }

    /** `Foo`, `?Foo` => `Foo`; unions, intersections and builtins => null. */
    public static function singleClassType(?Node $type): ?string
    {
        if ($type instanceof Node\NullableType) {
            $type = $type->type;
        }
        if ($type instanceof Node\Name) {
            $lower = $type->toLowerString();
            if (in_array($lower, ['self', 'static', 'parent'], true)) {
                return null;
            }
            return $type->toString();
        }
        return null;
    }

    /** Human signature `name($a, $b = ..., ...$rest)` for messages. */
    public static function signature(array $method): string
    {
        $parts = [];
        foreach ($method['params'] as $p) {
            $parts[] = ($p['variadic'] ? '...' : '') . '$' . $p['name'] . ($p['required'] || $p['variadic'] ? '' : ' = ...');
        }
        return $method['name'] . '(' . implode(', ', $parts) . ')';
    }
}
