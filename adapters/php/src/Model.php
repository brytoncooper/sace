<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

/**
 * SACE wire records and hashing. Every hash here must match `crates/sace-model/src/lib.rs`
 * byte for byte (same formulas as `adapters/py/sace_adapter_py.py`).
 */
final class Model
{
    public const LANGUAGE = 'php';

    /** Same bytes as `serde_json::to_vec` for strings, bools, ints, lists and ordered objects. */
    public static function canonicalJson(mixed $value): string
    {
        return json_encode(
            $value,
            JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE | JSON_UNESCAPED_LINE_TERMINATORS
                | JSON_INVALID_UTF8_SUBSTITUTE | JSON_THROW_ON_ERROR
        );
    }

    public static function sha256(string $text): string
    {
        return hash('sha256', $text);
    }

    public static function contract(string $surface): array
    {
        return [
            'contract_hash' => self::sha256(self::LANGUAGE . "\0" . $surface),
            'language' => self::LANGUAGE,
            'surface' => $surface,
        ];
    }

    public static function containerIdForPath(string $relPath): string
    {
        return 'ctr_' . substr(self::sha256($relPath), 0, 12);
    }

    public static function finalizeSymbol(array $sv): array
    {
        $sv['body_hash'] = self::sha256('body:' . $sv['language'] . "\0" . $sv['body']);
        $payload = 'ver:' . $sv['symbol_id'] . "\0" . ($sv['alive'] ? 'true' : 'false') . "\0"
            . $sv['body_hash'] . "\0" . $sv['kind'] . "\0" . $sv['display_name'] . "\0"
            . $sv['namespace'] . "\0" . $sv['container_id'] . "\0" . ($sv['parent_id'] ?? '') . "\0"
            . $sv['visibility'] . "\0" . $sv['doc'] . "\0" . $sv['contract']['contract_hash'] . "\0"
            . $sv['order_rank'];
        $sv['version_hash'] = self::sha256($payload);
        return $sv;
    }

    public static function finalizeContainer(array $ctr): array
    {
        $deps = [];
        foreach ($ctr['dep_order'] as $d) {
            $deps[] = ['container_id' => $d['container_id'], 'side_effect_only' => (bool) $d['side_effect_only']];
        }
        $ctr['container_hash'] = self::sha256(self::canonicalJson([
            $ctr['container_id'],
            $ctr['language'],
            $ctr['kind'],
            $ctr['path_meta'],
            array_values($ctr['members']),
            $deps,
            array_values($ctr['external_imports']),
            (bool) $ctr['ordering_sensitive'],
            (int) $ctr['order_ver'],
        ]));
        return $ctr;
    }

    /** @param array<string, array> $symbols @param array<string, array> $containers */
    public static function snapshotId(array $symbols, array $containers): string
    {
        ksort($symbols, SORT_STRING);
        ksort($containers, SORT_STRING);
        $symRoots = [];
        foreach ($symbols as $sid => $sv) {
            $symRoots[] = [(string) $sid, $sv['version_hash']];
        }
        $ctrRoots = [];
        foreach ($containers as $cid => $c) {
            $ctrRoots[] = [(string) $cid, $c['container_hash']];
        }
        return self::sha256(self::canonicalJson([$symRoots, $ctrRoots]));
    }

    /** A wire snapshot: maps are always JSON objects, even when empty. */
    public static function snapshot(array $symbols, array $containers): array
    {
        ksort($symbols, SORT_STRING);
        ksort($containers, SORT_STRING);
        return [
            'snapshot_id' => self::snapshotId($symbols, $containers),
            'symbols' => self::obj($symbols),
            'containers' => self::obj($containers),
        ];
    }

    /** Force a JSON object encoding for a possibly empty associative array. */
    public static function obj(array $map): array|\stdClass
    {
        return $map === [] ? new \stdClass() : $map;
    }

    /** Edges sorted like `BTreeSet<DependencyEdge>` (by `to`, then by `EdgeKind` variant order). */
    public static function sortEdges(array $edges): array
    {
        static $order = [
            'Calls' => 0, 'References' => 1, 'TypeRef' => 2, 'Instantiates' => 3, 'ChildOf' => 4,
            'Implements' => 5, 'Extends' => 6, 'TraitImpl' => 7, 'DerivesContract' => 8,
            'CrossLangContract' => 9, 'Unresolved' => 10,
        ];
        $uniq = [];
        foreach ($edges as $e) {
            $uniq[$e['to'] . "\0" . $e['kind']] = ['to' => $e['to'], 'kind' => $e['kind']];
        }
        $list = array_values($uniq);
        usort($list, static fn ($a, $b) => strcmp($a['to'], $b['to']) ?: (($order[$a['kind']] ?? 99) <=> ($order[$b['kind']] ?? 99)));
        return $list;
    }

    /** Rust importer's `sanitize` of a repo path without `.php` (same as the Python adapter). */
    public static function pathSlug(string $relPath): string
    {
        $stem = str_ends_with($relPath, '.php') ? substr($relPath, 0, -4) : $relPath;
        $slug = preg_replace('/[^A-Za-z0-9_]+/', '_', $stem) ?? $stem;
        $slug = trim($slug, '_');
        return $slug === '' ? 'x' : $slug;
    }

    public static function nameSlug(string $displayName): string
    {
        $slug = preg_replace('/[^A-Za-z0-9_]/', '_', $displayName) ?? '';
        return $slug === '' ? 'x' : $slug;
    }

    /** Readable `sym_php_<path>__<name>` id, salted only on a cross-file collision. */
    public static function uniqueSymbolId(array &$taken, string $candidate, string $salt): string
    {
        if (!isset($taken[$candidate])) {
            $taken[$candidate] = true;
            return $candidate;
        }
        for ($n = 0; ; $n++) {
            $alt = $candidate . '_' . substr(self::sha256($salt . '#' . $n), 0, 8);
            if (!isset($taken[$alt])) {
                $taken[$alt] = true;
                return $alt;
            }
        }
    }

    /** PHP name of a method symbol: `PostController::index` => `index` (a bare `index` stays). */
    public static function methodName(string $displayName): string
    {
        $base = self::baseName($displayName);
        $pos = strrpos($base, '::');
        return $pos === false ? $base : substr($base, $pos + 2);
    }

    /** `Foo#1` (second same-name declaration in one file) binds the PHP name `Foo`. */
    public static function baseName(string $displayName): string
    {
        $pos = strpos($displayName, '#');
        return $pos === false ? $displayName : substr($displayName, 0, $pos);
    }
}
