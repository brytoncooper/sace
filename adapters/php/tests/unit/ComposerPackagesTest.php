<?php

declare(strict_types=1);

use Sace\PhpAdapter\Composer;
use Sace\PhpAdapter\Importer;
use Sace\PhpAdapter\Model;
use Sace\PhpAdapter\Renamer;
use Sace\PhpAdapter\Server;
use Sace\PhpAdapter\View;

/*
 * Issue #252: monorepo scoping by Composer package (`composer.json`), not by Laravel's
 * `bootstrap/app.php`. None of these layouts has a `bootstrap/app.php` anywhere.
 */

/**
 * A plain Composer / Symfony-style monorepo: `packages/a` and `packages/b` each have their own
 * `composer.json` mapping `Acme\` => `src/`, and both declare `Acme\Clock`, `Acme\Service`,
 * a global `helper()` function and a global `FOO` constant. The root `composer.json` maps nothing.
 */
function composerPackagesLayout(): string
{
    $composer = json_encode(['name' => 'acme/pkg', 'require' => ['symfony/framework-bundle' => '^7.0'], 'autoload' => ['psr-4' => ['Acme\\' => 'src/']]], JSON_UNESCAPED_SLASHES);
    $files = [];
    foreach (['a' => 'Mailer', 'b' => 'Queue'] as $pkg => $dep) {
        $files["packages/{$pkg}/composer.json"] = $composer;
        $files["packages/{$pkg}/src/Clock.php"] = "<?php\n\nnamespace Acme;\n\nclass Clock\n{\n    public function now(): string\n    {\n        return '{$pkg}';\n    }\n}\n";
        $files["packages/{$pkg}/src/{$dep}.php"] = "<?php\n\nnamespace Acme;\n\nclass {$dep}\n{\n    public function send(): void\n    {\n    }\n}\n";
        // Same FQCN in both packages; the promoted `$out` is a Mailer in `a`, a Queue in `b`.
        $files["packages/{$pkg}/src/Service.php"] = "<?php\n\nnamespace Acme;\n\nclass Service\n{\n    public function __construct(private Clock \$clock, private {$dep} \$out)\n    {\n    }\n\n    public function tick(): string\n    {\n        // package {$pkg}\n        \$this->out->send();\n\n        return \$this->clock->now();\n    }\n}\n";
        $files["packages/{$pkg}/src/helpers.php"] = "<?php\n\nfunction helper(): string\n{\n    return '{$pkg}';\n}\n\nconst FOO = '{$pkg}';\n";
        $files["packages/{$pkg}/bin/boot.php"] = "<?php\n\necho helper() . FOO . '{$pkg}';\n";
    }
    return (string) realpath(T::repo($files, []));
}

/** Container path of each `refs` target of symbol `$sv` (by `$snap`), as `path:Kind`. @return list<string> */
function refPaths(array $snap, array $sv): array
{
    $out = [];
    foreach ($sv['refs'] as $e) {
        $out[] = ($snap['containers'][$snap['symbols'][$e['to']]['container_id'] ?? '']['path_meta'] ?? $e['to']) . ':' . $e['kind'];
    }
    sort($out, SORT_STRING);
    return array_values(array_unique($out));
}

/** `$snap` cut down to the containers at `$paths` (a closure slice). */
function sliceOf(array $snap, array $paths): array
{
    $part = $snap;
    $part['containers'] = array_filter($snap['containers'], static fn ($c) => in_array($c['path_meta'], $paths, true));
    $part['symbols'] = array_filter($snap['symbols'], static fn ($sv) => isset($part['containers'][$sv['container_id']]));
    return $part;
}

return [
    'package root is the nearest composer.json, bounded by the repo root' => function () {
        $root = composerPackagesLayout();
        T::eq('packages/a/', Composer::packageRoot($root, 'packages/a/src/Clock.php'));
        T::eq('packages/b/', Composer::packageRoot($root, 'packages/b/bin/boot.php'));
        T::eq('', Composer::packageRoot($root, 'tools/x.php'));
        T::eq('', Composer::packageRoot($root, 'x.php'));
        T::eq(null, Composer::packageRoot(null, 'packages/a/src/Clock.php'));
        $bare = T::tempDir('bare');
        @mkdir($bare . '/lib', 0777, true);
        T::eq(null, Composer::packageRoot($bare, 'lib/x.php'), 'no composer.json anywhere up the chain');
    },
    'composer monorepo without bootstrap/app.php: each package links its own same-FQCN class (#252)' => function () {
        $root = composerPackagesLayout();
        $snap = T::import($root);
        foreach (['a', 'b'] as $pkg) {
            $tick = T::sym($snap, 'Service::tick', "packages/{$pkg}/src/Service.php");
            T::contains("packages/{$pkg}/src/Clock.php:Calls", implode("\n", refPaths($snap, $tick)), "full import, package {$pkg}");
            T::notContains('packages/' . ($pkg === 'a' ? 'b' : 'a') . '/', implode("\n", refPaths($snap, $tick)), "no cross-package edge, package {$pkg}");
            // A closure slice without the class: the target comes from what the import learned.
            $part = sliceOf($snap, ["packages/{$pkg}/src/Service.php"]);
            $refs = Server::analyzeSymbol($part, $tick['symbol_id'])['refs'];
            T::eq(refPaths($snap, $tick), refPaths($snap, ['refs' => $refs]), "slice, package {$pkg}");
        }
        $services = [T::sym($snap, 'Service', 'packages/a/src/Service.php')['symbol_id'], T::sym($snap, 'Service', 'packages/b/src/Service.php')['symbol_id']];
        T::eq([], T::validate($snap, $services, $root), 'one Acme\\Service per package is no duplicate declaration');
    },
    'a package\'s own composer.json PSR-4 map namespaces its files (#252)' => function () {
        $root = composerPackagesLayout();
        $ctr = static fn (string $path) => ['container_id' => 'ctr_' . md5($path), 'language' => Model::LANGUAGE, 'kind' => 'module', 'path_meta' => $path, 'external_imports' => []];
        $containers = [];
        foreach (['packages/b/src/Jobs/Retry.php', 'packages/a/src/Clock.php', 'tools/Script.php'] as $p) {
            $c = $ctr($p);
            $containers[$c['container_id']] = $c;
        }
        $view = new View(['snapshot_id' => '', 'symbols' => [], 'containers' => $containers], $root);
        $ns = [];
        foreach ($containers as $cid => $c) {
            $ns[$c['path_meta']] = $view->namespaceOf($cid);
        }
        T::eq(['packages/b/src/Jobs/Retry.php' => 'Acme\\Jobs', 'packages/a/src/Clock.php' => 'Acme', 'tools/Script.php' => ''], $ns);
    },
    'lookup scope is an explicit argument: analysing one package never scopes later lookups (#252)' => function () {
        $root = composerPackagesLayout();
        $snap = T::import($root);
        $view = new View($snap, $root);
        $clockA = T::sym($snap, 'Clock', 'packages/a/src/Clock.php')['symbol_id'];
        $clockB = T::sym($snap, 'Clock', 'packages/b/src/Clock.php')['symbol_id'];
        $first = $view->classSymbol('Acme\\Clock', null);
        T::true(in_array($first, [$clockA, $clockB], true), 'unscoped: the first declarer');
        $other = $first === $clockA ? 'b' : 'a';
        // Analyse, validate and order imports from the OTHER package, through every entry point.
        $tick = T::sym($snap, 'Service::tick', "packages/{$other}/src/Service.php")['symbol_id'];
        $view->walker($tick);
        \Sace\PhpAdapter\Analyzer::edges($view, $tick);
        \Sace\PhpAdapter\Analyzer::routeRows($view, $tick);
        Importer::depOrder($view, (string) $snap['symbols'][$tick]['container_id']);
        (new \Sace\PhpAdapter\Validator($view))->run([$tick]);
        T::eq($first, $view->classSymbol('Acme\\Clock', null), 'unscoped lookup unchanged after analysing another package');
        T::eq($other === 'a' ? $clockA : $clockB, $view->classSymbol('Acme\\Clock', "packages/{$other}/src/Service.php"));
        T::true(!property_exists(View::class, 'scopePath'), 'View keeps no ambient scope');
    },
    'learned class hierarchies are per package: no cross-package bleed into rename (#252)' => function () {
        $root = composerPackagesLayout();
        $snap = T::import($root);
        $view = new View($snap, $root);
        $scopeA = $view->scopeRoot('packages/a/src/Service.php');
        $scopeB = $view->scopeRoot('packages/b/src/Service.php');
        T::true($scopeA !== $scopeB, 'distinct package scopes');
        $view->classInfo('Acme\\Service', 'packages/a/src/Service.php');
        $view->classInfo('Acme\\Service', 'packages/b/src/Service.php');
        T::eq('Acme\\Mailer', View::learnedClass('Acme\\Service', $scopeA)?->properties['out'] ?? null);
        T::eq('Acme\\Queue', View::learnedClass('Acme\\Service', $scopeB)?->properties['out'] ?? null);
        T::eq(null, View::learnedClass('Acme\\Service', null), 'a name two packages declare is ambiguous without a scope');
        T::true(View::learnedClass('Acme\\Mailer', null) !== null, 'a name only one package declares needs no scope');
        // Renaming Mailer::send touches package a's `$this->out->send()` (a Mailer) only.
        foreach (['a' => 1, 'b' => 0] as $pkg => $want) {
            $body = T::sym($snap, 'Service::tick', "packages/{$pkg}/src/Service.php")['body'];
            T::eq($want, Renamer::renameSymbolBody($body, 'Acme\\Mailer::send', 'deliver', false)['replacements'], "package {$pkg}");
        }
    },
    'colliding functions and constants across packages are all kept, each scoped to its package (#252)' => function () {
        $root = composerPackagesLayout();
        $snap = T::import($root);
        $view = new View($snap, $root);
        $idx = $view->index();
        T::eq(2, count($idx['alts']['functions']['helper'] ?? []), 'both helper() declarations indexed');
        T::eq(2, count($idx['alts']['constants']['FOO'] ?? []), 'both FOO declarations indexed');
        foreach (['a', 'b'] as $pkg) {
            $boot = T::sym($snap, '__stmt_1', "packages/{$pkg}/bin/boot.php");
            $want = ["packages/{$pkg}/src/helpers.php:Calls", "packages/{$pkg}/src/helpers.php:References"];
            T::eq($want, refPaths($snap, $boot), "full import, package {$pkg}");
            $refs = Server::analyzeSymbol(sliceOf($snap, ["packages/{$pkg}/bin/boot.php"]), $boot['symbol_id'])['refs'];
            T::eq($want, refPaths($snap, ['refs' => $refs]), "slice, package {$pkg}");
        }
        $helpers = [T::sym($snap, 'helper', 'packages/a/src/helpers.php')['symbol_id'], T::sym($snap, 'helper', 'packages/b/src/helpers.php')['symbol_id']];
        T::eq([], T::validate($snap, $helpers, $root), 'helper() in two packages is no duplicate declaration');
    },
    'a function declared twice inside one package is still a duplicate declaration' => function () {
        $fn = "<?php\n\nfunction helper(): string\n{\n    return 'x';\n}\n";
        $root = (string) realpath(T::repo([
            'packages/a/composer.json' => '{}',
            'packages/a/one.php' => $fn,
            'packages/a/lib/two.php' => $fn,
        ], []));
        $snap = T::import($root);
        $sid = T::sym($snap, 'helper', 'packages/a/one.php')['symbol_id'];
        T::contains('duplicate declaration of function helper', T::messages(T::validate($snap, [$sid], $root)));
    },
];
