<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

use PhpParser\Node;
use PhpParser\Node\Stmt;

/**
 * Lossless file <-> container layout.
 *
 * A PHP file is split into ordered items: header items (the `<?php` open tag, `declare`,
 * `namespace X;`, file-level `use` imports) that become `Container.external_imports`, and member
 * items (one per top-level declaration or statement group) that become symbol bodies.
 *
 * Projection joins the items in order. Between two items it inserts the default separator
 * (`"\n"` between two `use` imports, `"\n\n"` otherwise) unless the earlier item already ends
 * with whitespace, and ends the file with `"\n"` unless the last item already ends with
 * whitespace. On import, an item whose real gap to the next item differs from the default keeps
 * that gap as trailing whitespace, so `project(split(file)) === file` byte for byte. Every import
 * is verified against that identity; a file that would not round-trip (inline HTML, `?>`, braced
 * or multiple namespaces, `__halt_compiler`, parse errors) is kept as one opaque `file` member.
 * The one normalisation: a file with no final newline gets one.
 *
 * Methods: a top-level class / interface / trait / enum is split into a class "shell" (the full
 * declaration minus its trailing run of methods: header, attributes, PHPDoc, traits, constants,
 * cases, properties, any method that sits before one of those, and the closing `}`) plus one
 * `method` member per trailing method. Projection splices the method bodies back in, in order,
 * right before the shell's closing brace. A class is split only when that splice reproduces it
 * byte for byte; otherwise it stays one member.
 */
final class Layout
{
    public const CLASS_KINDS = ['class', 'interface', 'trait', 'enum'];
    /** Name of the throwaway class a bare method body is wrapped in to parse it. */
    public const HOST = '__SaceHost__';

    /**
     * @return array{opaque: bool, header: list<string>, members: list<array{kind: string, name: ?string, text: string, doc: string}>}
     */
    public static function split(string $src): array
    {
        if ($src === '') {
            return ['opaque' => false, 'header' => [], 'members' => []];
        }
        try {
            $layout = self::splitParsed($src);
        } catch (\Throwable) {
            $layout = null;
        }
        if ($layout !== null) {
            $expected = self::endsWithWs($src) || str_ends_with($src, "\n") ? $src : $src . "\n";
            $projected = self::join($layout['header'], array_map(
                static fn ($m) => ['symbol_id' => null, 'body' => $m['text'], 'kind' => $m['kind']],
                $layout['members']
            ), null)['text'];
            if ($projected === $expected) {
                return $layout;
            }
        }
        return self::opaque($src);
    }

    /** One verbatim `file` member (exact bytes; projection adds nothing but a missing final newline). */
    public static function opaque(string $src): array
    {
        $body = $src;
        if (str_ends_with($src, "\n") && !self::endsWithWs(substr($src, 0, -1))) {
            $body = substr($src, 0, -1);
        }
        return ['opaque' => true, 'header' => [], 'members' => [['kind' => 'file', 'name' => '__file', 'text' => $body, 'doc' => '']]];
    }

    private static function splitParsed(string $src): ?array
    {
        $parser = Parsing::parser();
        $stmts = $parser->parse($src);
        $tokens = $parser->getTokens();
        if ($stmts === null || $tokens === [] || $tokens[0]->id !== \T_OPEN_TAG || $tokens[0]->pos !== 0) {
            return null;
        }
        foreach ($tokens as $t) {
            if ($t->id === \T_INLINE_HTML || $t->id === \T_CLOSE_TAG || $t->id === \T_HALT_COMPILER) {
                return null;
            }
        }
        $lines = new LineIndex($src);

        // Flatten `namespace X;` (whose node spans the rest of the file) into its head + inner statements.
        $flat = [];
        $namespaces = 0;
        foreach ($stmts as $stmt) {
            if ($stmt instanceof Stmt\Namespace_) {
                $namespaces++;
                if ($namespaces > 1 || $stmt->getAttribute('kind') !== Stmt\Namespace_::KIND_SEMICOLON) {
                    return null;
                }
                $semi = self::nextTokenPos($tokens, $stmt->name !== null ? $stmt->name->getEndFilePos() + 1 : $stmt->getStartFilePos() + 9, ';');
                if ($semi === null) {
                    return null;
                }
                $flat[] = ['node' => $stmt, 'start' => $stmt->getStartFilePos(), 'end' => $semi + 1, 'role' => 'namespace'];
                foreach ($stmt->stmts as $inner) {
                    $flat[] = ['node' => $inner, 'start' => $inner->getStartFilePos(), 'end' => $inner->getEndFilePos() + 1, 'role' => null];
                }
                continue;
            }
            $flat[] = ['node' => $stmt, 'start' => $stmt->getStartFilePos(), 'end' => $stmt->getEndFilePos() + 1, 'role' => null];
        }

        // Items: [cstart, end, node|null, role]. Item 0 is the open tag.
        $items = [['cstart' => 0, 'end' => 5, 'node' => null, 'role' => 'open']];
        foreach ($flat as $f) {
            $node = $f['node'];
            $prev = &$items[count($items) - 1];
            $comments = $node->getComments();
            $cstart = $f['start'];
            $leading = [];
            foreach ($comments as $c) {
                if ($c->getStartFilePos() < $prev['end']) {
                    continue;
                }
                // A comment that starts on the line where the previous item ends trails that item.
                if ($leading === [] && $lines->lineOf($c->getStartFilePos()) === $lines->lineOf($prev['end'] - 1)
                    && $prev['role'] !== 'open') {
                    $prev['end'] = $c->getEndFilePos() + 1;
                    continue;
                }
                $leading[] = $c;
            }
            if ($node instanceof Stmt\Nop) {
                // Trailing comments of a statement list / a stray `;`: glue to the previous item.
                $end = $prev['end'];
                foreach ($leading as $c) {
                    $end = max($end, $c->getEndFilePos() + 1);
                }
                if ($node->getStartFilePos() >= 0 && $node->getEndFilePos() >= $node->getStartFilePos()) {
                    $end = max($end, $node->getEndFilePos() + 1);
                }
                if ($prev['role'] === 'open' && $leading !== []) {
                    unset($prev);
                    $items[] = ['cstart' => $leading[0]->getStartFilePos(), 'end' => $end, 'node' => null, 'role' => 'comment'];
                    continue;
                }
                $prev['end'] = $end;
                unset($prev);
                continue;
            }
            unset($prev);
            if ($leading !== []) {
                $cstart = min($cstart, $leading[0]->getStartFilePos());
            }
            $items[] = ['cstart' => $cstart, 'end' => $f['end'], 'node' => $node, 'role' => $f['role']];
        }

        // Header vs members.
        $header = [];
        $members = [];
        $leadingPhase = true;
        foreach ($items as $it) {
            $node = $it['node'];
            $isHeader = $it['role'] === 'open' || $it['role'] === 'namespace'
                || ($leadingPhase && ($it['role'] === 'comment'
                    || $node instanceof Stmt\Use_ || $node instanceof Stmt\GroupUse
                    || ($node instanceof Stmt\Declare_ && $node->stmts === null)));
            if ($isHeader && $leadingPhase) {
                $header[] = $it;
                continue;
            }
            $leadingPhase = false;
            [$kind, $name, $doc] = self::classify($node);
            $it['kind'] = $kind;
            $it['name'] = $name;
            $it['doc'] = $doc;
            $members[] = $it;
        }

        // Consecutive plain statements with no blank line between them form one member.
        $grouped = [];
        foreach ($members as $m) {
            $last = count($grouped) - 1;
            if ($last >= 0 && $m['kind'] === 'statement' && $grouped[$last]['kind'] === 'statement') {
                $gap = substr($src, $grouped[$last]['end'], $m['cstart'] - $grouped[$last]['end']);
                if (substr_count($gap, "\n") <= 1) {
                    $grouped[$last]['end'] = $m['end'];
                    continue;
                }
            }
            $grouped[] = $m;
        }

        $all = array_merge($header, $grouped);
        $n = count($all);
        $texts = [];
        for ($i = 0; $i < $n; $i++) {
            $texts[$i] = substr($src, $all[$i]['cstart'], $all[$i]['end'] - $all[$i]['cstart']);
        }
        $out = [];
        for ($i = 0; $i < $n; $i++) {
            $text = $texts[$i];
            $gapEnd = $i + 1 < $n ? $all[$i + 1]['cstart'] : strlen($src);
            $gap = substr($src, $all[$i]['end'], $gapEnd - $all[$i]['end']);
            if (trim($gap, " \t\n\r\f\v") !== '') {
                return null;
            }
            if ($i + 1 < $n) {
                if ($gap === '') {
                    return null;
                }
                if ($gap !== self::separator($text, $texts[$i + 1])) {
                    $text .= $gap;
                }
            } elseif ($gap !== "\n" && $gap !== '') {
                $text .= $gap;
            }
            $out[$i] = $text;
        }

        $headerOut = [];
        $membersOut = [];
        foreach ($all as $i => $it) {
            if ($i < count($header)) {
                $headerOut[] = $out[$i];
                continue;
            }
            $entry = ['kind' => $it['kind'], 'name' => $it['name'], 'text' => $out[$i], 'doc' => $it['doc']];
            if (in_array($it['kind'], self::CLASS_KINDS, true) && $it['node'] instanceof Stmt\ClassLike) {
                $split = self::splitClass($src, $it['node'], $it['cstart'], $it['end'], $lines);
                if ($split !== null) {
                    // The shell keeps the gap to the next top-level item.
                    $entry['text'] = $split['shell'] . substr($out[$i], strlen($texts[$i]));
                    $membersOut[] = $entry;
                    foreach ($split['methods'] as $m) {
                        $membersOut[] = ['kind' => 'method', 'name' => $it['name'] . '::' . $m['name'], 'text' => $m['text'], 'doc' => $m['doc'], 'public' => $m['public']];
                    }
                    continue;
                }
            }
            $membersOut[] = $entry;
        }
        return ['opaque' => false, 'header' => $headerOut, 'members' => $membersOut];
    }

    /**
     * Split the trailing methods off a class-like declaration `$src[$cstart, $end)`.
     *
     * Each method's text runs from the start of the line holding its first PHPDoc / comment /
     * attribute (indentation included) to its closing `}` (or `;`), plus any comment on that
     * same line. A gap to the next method other than one blank line, and a gap before the
     * class's `}` other than a single newline, is kept as trailing whitespace of the method.
     *
     * @return ?array{shell: string, methods: list<array{name: string, text: string, doc: string}>}
     */
    private static function splitClass(string $src, Stmt\ClassLike $node, int $cstart, int $end, LineIndex $lines): ?array
    {
        $close = $node->getEndFilePos();
        if (($src[$close] ?? '') !== '}' || $close >= $end) {
            return null;
        }
        $stmts = array_values($node->stmts);
        $last = -1;
        foreach ($stmts as $k => $st) {
            if (!$st instanceof Stmt\ClassMethod && !$st instanceof Stmt\Nop) {
                $last = $k;
            }
        }
        $methods = [];
        $trailing = [];
        for ($k = $last + 1, $n = count($stmts); $k < $n; $k++) {
            $st = $stmts[$k];
            if ($st instanceof Stmt\ClassMethod) {
                if ($trailing !== []) {
                    return null;
                }
                $methods[] = $st;
            } elseif ($methods === []) {
                return null;
            } else {
                $trailing[] = $st;
            }
        }
        if ($methods === []) {
            return null;
        }
        if ($last >= 0) {
            $headEnd = $stmts[$last]->getEndFilePos() + 1;
        } else {
            // No member before the methods: the head ends at the `{` that opens the body.
            $first = $methods[0]->getStartFilePos();
            foreach ($methods[0]->getComments() as $c) {
                $first = min($first, $c->getStartFilePos());
            }
            $j = $first - 1;
            while ($j > $cstart && strspn($src[$j], " \t\n\r\f\v") === 1) {
                $j--;
            }
            if (($src[$j] ?? '') !== '{') {
                return null;
            }
            $headEnd = $j + 1;
        }

        $spans = [];
        $prevEnd = $headEnd;
        foreach ($methods as $i => $m) {
            $start = $m->getStartFilePos();
            $lead = null;
            foreach ($m->getComments() as $c) {
                $cs = $c->getStartFilePos();
                if ($cs < $prevEnd) {
                    continue;
                }
                // A comment on the line where the previous item ends trails that item.
                if ($lead === null && $lines->lineOf($cs) === $lines->lineOf($prevEnd - 1)) {
                    $prevEnd = $c->getEndFilePos() + 1;
                    if ($i === 0) {
                        $headEnd = $prevEnd;
                    } else {
                        $spans[$i - 1]['end'] = $prevEnd;
                    }
                    continue;
                }
                $lead ??= $cs;
            }
            if ($lead !== null) {
                $start = min($start, $lead);
            }
            $nl = strrpos(substr($src, 0, $start), "\n");
            $lineStart = $nl === false ? 0 : $nl + 1;
            if ($lineStart >= $prevEnd && trim(substr($src, $lineStart, $start - $lineStart), " \t") === '') {
                $start = $lineStart;
            }
            $spans[$i] = ['start' => $start, 'end' => $m->getEndFilePos() + 1, 'node' => $m];
            $prevEnd = $spans[$i]['end'];
        }
        $k = count($spans);
        foreach ($trailing as $nop) {
            foreach ($nop->getComments() as $c) {
                $spans[$k - 1]['end'] = max($spans[$k - 1]['end'], $c->getEndFilePos() + 1);
            }
        }

        $isWs = static fn (string $s): bool => strspn($s, " \t\n\r\f\v") === strlen($s);
        $gap0 = substr($src, $headEnd, $spans[0]['start'] - $headEnd);
        if (!$isWs($gap0)) {
            return null;
        }
        $out = [];
        for ($i = 0; $i < $k; $i++) {
            $raw = substr($src, $spans[$i]['start'], $spans[$i]['end'] - $spans[$i]['start']);
            $to = $i + 1 < $k ? $spans[$i + 1]['start'] : $close;
            if ($to < $spans[$i]['end']) {
                return null;
            }
            $gap = substr($src, $spans[$i]['end'], $to - $spans[$i]['end']);
            if (!$isWs($gap) || ($gap === '' && $i + 1 < $k)) {
                return null;
            }
            $default = $i + 1 < $k ? "\n\n" : "\n";
            $out[] = [
                'name' => $spans[$i]['node']->name->toString(),
                'text' => $raw . ($gap === $default ? '' : $gap),
                'doc' => self::docOf($spans[$i]['node']),
                'public' => $spans[$i]['node']->isPublic(),
            ];
        }
        $shell = substr($src, $cstart, $headEnd - $cstart) . $gap0 . substr($src, $close, $end - $close);
        $composed = self::compose($shell, array_column($out, 'text'));
        if ($composed['text'] !== substr($src, $cstart, $end - $cstart)) {
            return null;
        }
        return ['shell' => $shell, 'methods' => $out];
    }

    /**
     * Splice method bodies into a class shell, right before its closing brace.
     *
     * `head` is the shell up to its last non-whitespace character before the closing `}`, and
     * `gap` the whitespace after it (a newline when there is none). The result is
     * `head . gap . m1 . sep . m2 ... mk . end . "}" ...`, where `sep` is a blank line and `end`
     * a newline, each left out after a method that already ends with whitespace.
     *
     * @param list<string> $children method bodies in order
     * @return array{text: string, parts: list<array{child: ?int, start: int, end: int}>, ranges: array<int, array{0: int, 1: int}>}
     */
    public static function compose(string $shell, array $children): array
    {
        if ($children === []) {
            return ['text' => $shell, 'parts' => [['child' => null, 'start' => 0, 'end' => strlen($shell)]], 'ranges' => []];
        }
        $close = self::closingBrace($shell);
        if ($close === null) {
            $before = $shell . (self::endsWithWs($shell) || $shell === '' ? '' : "\n\n");
            $after = '';
        } else {
            $pre = substr($shell, 0, $close);
            $head = rtrim($pre, " \t\n\r\f\v");
            $gap = substr($pre, strlen($head));
            $before = $head . ($gap === '' ? "\n" : $gap);
            $after = substr($shell, $close);
        }
        $text = $before;
        $parts = [['child' => null, 'start' => 0, 'end' => strlen($before)]];
        $ranges = [];
        $n = count($children);
        foreach (array_values($children) as $i => $body) {
            $start = strlen($text);
            $text .= $body;
            $ranges[$i] = [$start, strlen($text)];
            if (!self::endsWithWs($body)) {
                $text .= $i + 1 < $n ? "\n\n" : "\n";
            }
            $parts[] = ['child' => $i, 'start' => $start, 'end' => strlen($text)];
        }
        if ($after !== '') {
            $parts[] = ['child' => null, 'start' => strlen($text), 'end' => strlen($text) + strlen($after)];
            $text .= $after;
        }
        return ['text' => $text, 'parts' => $parts, 'ranges' => $ranges];
    }

    /** Byte offset of a class shell's closing `}` (the last `}` token), or null. */
    public static function closingBrace(string $shell): ?int
    {
        $r = rtrim($shell, " \t\n\r\f\v");
        $nl = strrpos($r, "\n");
        if (str_ends_with($r, '}') && trim($nl === false ? $r : substr($r, $nl + 1)) === '}') {
            return strlen($r) - 1;
        }
        $tokens = \PhpToken::tokenize('<?php ' . $shell);
        for ($i = count($tokens) - 1; $i >= 0; $i--) {
            if ($tokens[$i]->text === '}') {
                return $tokens[$i]->pos - 6;
            }
        }
        return null;
    }

    /**
     * Is `$body` a method declaration (as stored for a `method` symbol) rather than file-level
     * code? Leading comments and attributes are skipped; a visibility / `static` / `abstract` /
     * `final` / `readonly` modifier means yes, and a bare `function` means yes only when the body
     * does not parse as a top-level function.
     */
    public static function isMethodSnippet(string $body): bool
    {
        $tokens = \PhpToken::tokenize('<?php ' . $body);
        $depth = 0;
        foreach ($tokens as $i => $t) {
            if ($i === 0 || $t->isIgnorable()) {
                continue;
            }
            if ($depth > 0) {
                if ($t->text === '[' || $t->id === \T_ATTRIBUTE) {
                    $depth++;
                } elseif ($t->text === ']') {
                    $depth--;
                }
                continue;
            }
            if ($t->id === \T_ATTRIBUTE) {
                $depth = 1;
                continue;
            }
            if ($t->is([\T_PUBLIC, \T_PROTECTED, \T_PRIVATE, \T_STATIC, \T_ABSTRACT, \T_FINAL, \T_READONLY])) {
                return true;
            }
            if ($t->id === \T_FUNCTION) {
                try {
                    Parsing::parser()->parse("<?php\n" . $body);
                    return false;
                } catch (\PhpParser\Error) {
                    return self::parseMethod($body)['method'] !== null;
                }
            }
            return false;
        }
        return false;
    }

    /** Text that wraps a bare method body in the throwaway host class (`prefix . body . suffix`). */
    public static function methodWrap(): array
    {
        return ["class " . self::HOST . "\n{\n", "\n}\n"];
    }

    /**
     * Parse a bare method body inside the throwaway host class (names resolved).
     *
     * @return array{method: ?Stmt\ClassMethod, error: ?\PhpParser\Error, stmts: array}
     */
    public static function parseMethod(string $body, string $header = "<?php\n"): array
    {
        [$pre, $post] = self::methodWrap();
        $parsed = Parsing::parseResolved($header . $pre . $body . $post);
        if ($parsed['error'] !== null) {
            return ['method' => null, 'error' => $parsed['error'], 'stmts' => []];
        }
        foreach (Parsing::flatten($parsed['stmts']) as $s) {
            if ($s instanceof Stmt\Class_ && $s->name !== null && $s->name->toString() === self::HOST) {
                $real = array_values(array_filter($s->stmts, static fn ($x) => !$x instanceof Stmt\Nop));
                if (count($real) === 1 && $real[0] instanceof Stmt\ClassMethod) {
                    return ['method' => $real[0], 'error' => null, 'stmts' => $parsed['stmts']];
                }
            }
        }
        return ['method' => null, 'error' => null, 'stmts' => $parsed['stmts']];
    }

    /** @return array{0: string, 1: ?string, 2: string} kind, PHP name (null for statements), doc */
    public static function classify(?Node $node): array
    {
        $doc = $node !== null ? self::docOf($node) : '';
        return match (true) {
            $node instanceof Stmt\Class_ && $node->name !== null => ['class', $node->name->toString(), $doc],
            $node instanceof Stmt\Interface_ => ['interface', $node->name->toString(), $doc],
            $node instanceof Stmt\Trait_ => ['trait', $node->name->toString(), $doc],
            $node instanceof Stmt\Enum_ => ['enum', $node->name->toString(), $doc],
            $node instanceof Stmt\Function_ => ['function', $node->name->toString(), $doc],
            $node instanceof Stmt\ClassMethod => ['method', $node->name->toString(), $doc],
            $node instanceof Stmt\Const_ => ['constant', $node->consts[0]->name->toString(), $doc],
            $node instanceof Stmt\Expression && ($d = self::defineName($node)) !== null => ['constant', $d, $doc],
            $node instanceof Stmt\If_ && ($g = self::guardedFunction($node)) !== null => ['function', $g->name->toString(), self::docOf($g) ?: $doc],
            $node instanceof Stmt\Return_ && $node->expr instanceof Node\Expr\New_ && $node->expr->class instanceof Stmt\Class_ => ['anonymous_class', '__return', $doc],
            $node instanceof Stmt\Return_ => ['return', '__return', $doc],
            $node instanceof Stmt\Use_ || $node instanceof Stmt\GroupUse => ['import', null, ''],
            default => ['statement', null, ''],
        };
    }

    public static function defineName(Stmt\Expression $node): ?string
    {
        $e = $node->expr;
        if ($e instanceof Node\Expr\FuncCall && $e->name instanceof Node\Name && $e->name->toLowerString() === 'define'
            && isset($e->args[0]) && $e->args[0] instanceof Node\Arg && $e->args[0]->value instanceof Node\Scalar\String_) {
            return $e->args[0]->value->value;
        }
        return null;
    }

    /** `if (! function_exists('x')) { function x() {...} }`, the Laravel helper-file idiom. */
    public static function guardedFunction(Stmt\If_ $node): ?Stmt\Function_
    {
        if ($node->elseifs !== [] || $node->else !== null) {
            return null;
        }
        $real = array_values(array_filter($node->stmts, static fn ($s) => !$s instanceof Stmt\Nop));
        if (count($real) !== 1 || !$real[0] instanceof Stmt\Function_) {
            return null;
        }
        $cond = $node->cond;
        if ($cond instanceof Node\Expr\BooleanNot && $cond->expr instanceof Node\Expr\FuncCall
            && $cond->expr->name instanceof Node\Name && $cond->expr->name->toLowerString() === 'function_exists') {
            return $real[0];
        }
        return null;
    }

    public static function docOf(Node $node): string
    {
        $doc = $node->getDocComment();
        if ($doc === null) {
            return '';
        }
        $lines = preg_split('/\R/', $doc->getText()) ?: [];
        $out = [];
        foreach ($lines as $line) {
            $line = preg_replace('#^\s*/\*\*\s?|\s*\*/\s*$|^\s*\*\s?#', '', $line) ?? $line;
            if (str_contains($line, '@sace-contract')) {
                continue;
            }
            $out[] = rtrim($line);
        }
        return trim(implode("\n", $out));
    }

    private static function nextTokenPos(array $tokens, int $from, string $text): ?int
    {
        foreach ($tokens as $t) {
            if ($t->pos >= $from && $t->text === $text) {
                return $t->pos;
            }
        }
        return null;
    }

    public static function endsWithWs(string $text): bool
    {
        return $text !== '' && strspn($text, " \t\n\r\f\v", -1) === 1;
    }

    /** `use` import statement (after any leading comments)? */
    public static function isUseItem(string $text): bool
    {
        $t = ltrim($text);
        while (true) {
            if (str_starts_with($t, '//') || (str_starts_with($t, '#') && !str_starts_with($t, '#['))) {
                $nl = strpos($t, "\n");
                if ($nl === false) {
                    return false;
                }
                $t = ltrim(substr($t, $nl + 1));
                continue;
            }
            if (str_starts_with($t, '/*')) {
                $close = strpos($t, '*/');
                if ($close === false) {
                    return false;
                }
                $t = ltrim(substr($t, $close + 2));
                continue;
            }
            break;
        }
        return (bool) preg_match('/^use\s/i', $t);
    }

    public static function separator(string $prev, string $next): string
    {
        return self::isUseItem($prev) && self::isUseItem($next) ? "\n" : "\n\n";
    }

    public static function startsWithOpenTag(string $text): bool
    {
        return str_starts_with($text, '<?');
    }

    /**
     * Assemble a file from header entries and ordered members.
     *
     * A `method` member belongs to the class-like member before it (with only methods in
     * between) and is spliced into that class shell (see `compose`). A method with no such host
     * is emitted as a top-level item, which then fails validation as a syntax error.
     *
     * @param list<string> $header
     * @param list<array{symbol_id: ?string, body: string, kind: string}> $members
     * @param ?string $autoNamespace namespace to declare when the container has no header at all
     * @return array{text: string, maps: list<array>, ranges: array<string, array{0:int,1:int}>, header_end: int, hosts: array<string, string>, children: array<string, list<string>>}
     */
    public static function join(array $header, array $members, ?string $autoNamespace): array
    {
        $items = [];
        foreach ($header as $h) {
            $items[] = ['sid' => null, 'text' => (string) $h, 'children' => []];
        }
        $opaque = $members !== [] && $members[0]['kind'] === 'file';
        $first = $items[0]['text'] ?? ($members[0]['body'] ?? '');
        if (!$opaque && !self::startsWithOpenTag($first)) {
            $synth = [['sid' => null, 'text' => '<?php', 'children' => []]];
            if ($header === [] && $autoNamespace !== null && $autoNamespace !== '') {
                $synth[] = ['sid' => null, 'text' => 'namespace ' . $autoNamespace . ';', 'children' => []];
            }
            $items = array_merge($synth, $items);
        }
        $headerCount = count($items);
        $lastKind = null;
        foreach ($members as $m) {
            $last = count($items) - 1;
            if ($m['kind'] === 'method' && $last >= $headerCount && in_array($lastKind, self::CLASS_KINDS, true)) {
                $items[$last]['children'][] = ['sid' => $m['symbol_id'], 'body' => (string) $m['body']];
                continue;
            }
            $items[] = ['sid' => $m['symbol_id'], 'text' => (string) $m['body'], 'children' => []];
            $lastKind = $m['kind'];
        }
        $hosts = [];
        $children = [];
        foreach ($items as $k => $it) {
            if ($it['children'] === []) {
                continue;
            }
            $c = self::compose($it['text'], array_column($it['children'], 'body'));
            $items[$k]['text'] = $c['text'];
            $items[$k]['composed'] = $c;
            foreach ($it['children'] as $child) {
                if ($child['sid'] !== null && $it['sid'] !== null) {
                    $hosts[$child['sid']] = $it['sid'];
                    $children[$it['sid']][] = $child['sid'];
                }
            }
        }

        $text = '';
        $maps = [];
        $ranges = [];
        $headerEnd = 0;
        $n = count($items);
        $pending = '';
        for ($i = 0; $i < $n; $i++) {
            $it = $items[$i];
            $body = $it['text'];
            $chunk = $body;
            if ($i + 1 < $n) {
                if (!self::endsWithWs($body)) {
                    $chunk .= self::separator($body, $items[$i + 1]['text']);
                }
            } elseif (!self::endsWithWs($body)) {
                $chunk .= "\n";
            }
            if ($i < $headerCount) {
                $pending .= $chunk;
                if ($i + 1 === $headerCount) {
                    $maps[] = ['start_byte' => 0, 'end_byte' => strlen($pending), 'symbol_id' => null, 'line_offset' => 0];
                    $text .= $pending;
                    $headerEnd = strlen($text);
                }
                continue;
            }
            $start = strlen($text);
            $text .= $chunk;
            if ($it['sid'] !== null) {
                $ranges[$it['sid']] = [$start, $start + strlen($body)];
            }
            if (!isset($it['composed'])) {
                $maps[] = ['start_byte' => $start, 'end_byte' => strlen($text), 'symbol_id' => $it['sid'], 'line_offset' => 1];
                continue;
            }
            $parts = $it['composed']['parts'];
            $lastPart = count($parts) - 1;
            foreach ($parts as $p => $part) {
                $sid = $part['child'] === null ? $it['sid'] : $it['children'][$part['child']]['sid'];
                $maps[] = [
                    'start_byte' => $start + $part['start'],
                    'end_byte' => $p === $lastPart ? strlen($text) : $start + $part['end'],
                    'symbol_id' => $sid,
                    'line_offset' => 1,
                ];
            }
            foreach ($it['composed']['ranges'] as $ci => [$a, $b]) {
                $csid = $it['children'][$ci]['sid'];
                if ($csid !== null) {
                    $ranges[$csid] = [$start + $a, $start + $b];
                }
            }
        }
        return ['text' => $text, 'maps' => $maps, 'ranges' => $ranges, 'header_end' => $headerEnd, 'hosts' => $hosts, 'children' => $children];
    }
}
