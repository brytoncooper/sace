<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

use PhpParser\ErrorHandler;
use PhpParser\NodeTraverser;
use PhpParser\NodeVisitor\NameResolver;
use PhpParser\Parser;
use PhpParser\ParserFactory;

/** Shared `nikic/php-parser` instances and helpers. */
final class Parsing
{
    private static ?Parser $parser = null;

    public static function parser(): Parser
    {
        return self::$parser ??= (new ParserFactory())->createForNewestSupportedVersion();
    }

    /**
     * Parse `$code` and resolve every class / function / constant name against its file's
     * `namespace` and `use` imports (names become `FullyQualified`, unqualified function and
     * constant names get a `namespacedName` attribute).
     *
     * @return array{stmts: array, error: ?\PhpParser\Error}
     */
    public static function parseResolved(string $code): array
    {
        $parser = self::parser();
        try {
            $stmts = $parser->parse($code) ?? [];
        } catch (\PhpParser\Error $e) {
            return ['stmts' => [], 'error' => $e];
        }
        $traverser = new NodeTraverser();
        $traverser->addVisitor(new NameResolver(new ErrorHandler\Collecting(), ['replaceNodes' => true]));
        $stmts = $traverser->traverse($stmts);
        return ['stmts' => $stmts, 'error' => null];
    }

    /** Top-level statements with `namespace X;` bodies flattened into the list. */
    public static function flatten(array $stmts): array
    {
        $out = [];
        foreach ($stmts as $s) {
            if ($s instanceof \PhpParser\Node\Stmt\Namespace_) {
                foreach (self::flatten($s->stmts) as $inner) {
                    $out[] = $inner;
                }
                continue;
            }
            $out[] = $s;
        }
        return $out;
    }
}
