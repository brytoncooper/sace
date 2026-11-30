<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

use PhpParser\Node;
use PhpParser\Node\Expr;
use PhpParser\Node\Name;
use PhpParser\Node\Scalar;
use PhpParser\Node\Stmt;
use PhpParser\NodeVisitorAbstract;

/** Collects the nodes {@see Mover} rewrites or reports, after name resolution. */
final class MoverCollector extends NodeVisitorAbstract
{
    private const MORPH_METHODS = ['morphto', 'morphone', 'morphmany', 'morphtomany', 'morphedbymany'];

    /** @var list<array{0: Name, 1: string}> name node + 'class' | 'function' | 'const' */
    public array $names = [];
    /** @var list<Scalar\String_> */
    public array $strings = [];
    /** @var list<array{0: Node, 1: string}> runtime class-name builders + their literal prefix */
    public array $dynamic = [];
    /** @var list<string> FQCNs aliased by Relation::morphMap / enforceMorphMap */
    public array $morphMaps = [];
    /** @var list<array{name: string, extends: ?string, implements: list<string>, traits: list<string>}> */
    public array $classes = [];
    public bool $morphCalls = false;

    /** @var \SplObjectStorage<Node, string> */
    private \SplObjectStorage $typed;
    /** @var \SplObjectStorage<Node, true> */
    private \SplObjectStorage $skip;
    /** @var \SplObjectStorage<Node, true> strings already reported as part of a builder */
    private \SplObjectStorage $inBuilder;

    public function __construct()
    {
        $this->typed = new \SplObjectStorage();
        $this->skip = new \SplObjectStorage();
        $this->inBuilder = new \SplObjectStorage();
    }

    public function enterNode(Node $node)
    {
        if ($node instanceof Stmt\Use_ || $node instanceof Stmt\GroupUse) {
            return \PhpParser\NodeVisitor::DONT_TRAVERSE_CHILDREN;
        }
        if ($node instanceof Stmt\Namespace_ && $node->name !== null) {
            $this->skip[$node->name] = true;
        }
        if ($node instanceof Expr\FuncCall && $node->name instanceof Name) {
            $this->typed[$node->name] = 'function';
            $fn = strtolower($node->name->getLast());
            if (in_array($fn, ['sprintf', 'vsprintf', 'printf'], true) && ($node->args[0] ?? null) instanceof Node\Arg && $node->args[0]->value instanceof Scalar\String_) {
                $fmt = $node->args[0]->value->value;
                $pct = strpos($fmt, '%');
                if ($pct !== false) {
                    $this->dynamic[] = [$node, substr($fmt, 0, $pct)];
                }
            }
        }
        if ($node instanceof Expr\ConstFetch) {
            $this->typed[$node->name] = 'const';
        }
        if ($node instanceof Name) {
            if (!isset($this->skip[$node])) {
                $this->names[] = [$node, $this->typed[$node] ?? 'class'];
            }
            return null;
        }
        if ($node instanceof Scalar\String_) {
            $this->strings[] = $node;
            return null;
        }
        if ($node instanceof Expr\BinaryOp\Concat && !isset($this->inBuilder[$node])) {
            $left = $node;
            while ($left instanceof Expr\BinaryOp\Concat) {
                $this->inBuilder[$left] = true;
                $left = $left->left;
            }
            if ($left instanceof Scalar\String_ && str_contains($left->value, '\\')) {
                $this->dynamic[] = [$node, self::prefixUpToSeparator($left->value)];
            }
        }
        if ($node instanceof Scalar\InterpolatedString && ($node->parts[0] ?? null) instanceof Node\InterpolatedStringPart) {
            $first = $node->parts[0]->value;
            if (str_contains($first, '\\')) {
                $this->dynamic[] = [$node, self::prefixUpToSeparator($first)];
            }
        }
        return null;
    }

    /** Class facts and morph maps need their children's names resolved: read them on leave. */
    public function leaveNode(Node $node)
    {
        if ($node instanceof Expr\StaticCall && $node->class instanceof Name && $node->name instanceof Node\Identifier) {
            $cls = $node->class->getAttribute('resolvedName');
            $cls = $cls instanceof Name ? strtolower($cls->toString()) : strtolower($node->class->toString());
            $method = strtolower($node->name->toString());
            if (in_array($method, ['morphmap', 'enforcemorphmap', 'requiremorphmap'], true) && str_ends_with($cls, 'relation') && ($node->args[0] ?? null) instanceof Node\Arg && $node->args[0]->value instanceof Expr\Array_) {
                foreach ($node->args[0]->value->items as $item) {
                    $v = $item?->value;
                    if ($v instanceof Expr\ClassConstFetch && $v->class instanceof Name && $v->name instanceof Node\Identifier && strtolower($v->name->toString()) === 'class') {
                        $r = $v->class->getAttribute('resolvedName');
                        $this->morphMaps[] = $r instanceof Name ? $r->toString() : $v->class->toString();
                    } elseif ($v instanceof Scalar\String_) {
                        $this->morphMaps[] = ltrim($v->value, '\\');
                    }
                }
            }
        }
        if ($node instanceof Expr\MethodCall && $node->name instanceof Node\Identifier && in_array(strtolower($node->name->toString()), self::MORPH_METHODS, true)) {
            $this->morphCalls = true;
        }
        if ($node instanceof Stmt\ClassLike && $node->name !== null && $node->name->toString() !== Layout::HOST) {
            $ns = $node->getAttribute('namespacedName');
            $fq = $node->namespacedName?->toString() ?? ($ns instanceof Name ? $ns->toString() : $node->name->toString());
            $res = static function (?Name $n): ?string {
                if ($n === null) {
                    return null;
                }
                $r = $n->getAttribute('resolvedName');
                return $r instanceof Name ? $r->toString() : $n->toString();
            };
            $traits = [];
            foreach ($node->stmts as $s) {
                if ($s instanceof Stmt\TraitUse) {
                    foreach ($s->traits as $t) {
                        $traits[] = (string) $res($t);
                    }
                }
            }
            $implements = [];
            if ($node instanceof Stmt\Class_ || $node instanceof Stmt\Enum_) {
                foreach ($node->implements as $i) {
                    $implements[] = (string) $res($i);
                }
            }
            if ($node instanceof Stmt\Interface_) {
                foreach ($node->extends as $i) {
                    $implements[] = (string) $res($i);
                }
            }
            $this->classes[] = [
                'name' => $fq,
                'extends' => $node instanceof Stmt\Class_ ? $res($node->extends) : null,
                'implements' => $implements,
                'traits' => $traits,
            ];
        }
        return null;
    }

    private static function prefixUpToSeparator(string $s): string
    {
        $p = strrpos($s, '\\');
        return $p === false ? '' : substr($s, 0, $p + 1);
    }
}
