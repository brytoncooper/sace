<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

/** Byte offset -> 1-based line lookups. */
final class LineIndex
{
    /** @var list<int> */
    private array $starts = [0];

    public function __construct(string $text)
    {
        $offset = 0;
        while (($pos = strpos($text, "\n", $offset)) !== false) {
            $this->starts[] = $pos + 1;
            $offset = $pos + 1;
        }
    }

    public function lineOf(int $byte): int
    {
        $lo = 0;
        $hi = count($this->starts) - 1;
        while ($lo < $hi) {
            $mid = intdiv($lo + $hi + 1, 2);
            if ($this->starts[$mid] <= $byte) {
                $lo = $mid;
            } else {
                $hi = $mid - 1;
            }
        }
        return $lo + 1;
    }
}
