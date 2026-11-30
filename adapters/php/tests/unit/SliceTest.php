<?php

declare(strict_types=1);

use Sace\PhpAdapter\Server;

/** Keep only the listed containers (and their members), like an engine closure slice. */
function slice(array $snap, array $paths): array
{
    $out = $snap;
    $out['containers'] = array_filter($snap['containers'], static fn ($c) => in_array($c['path_meta'], $paths, true));
    $out['symbols'] = array_filter($snap['symbols'], static fn ($sv) => isset($out['containers'][$sv['container_id']]));
    return $out;
}

return [
    'a body edited inside a closure slice still gets edges to classes outside the slice' => function () {
        $snap = T::fixture();
        Server::$repoRoot = realpath(T::FIXTURE);
        $part = slice($snap, ['app/Observers/PostObserver.php']);
        $obs = T::sym($part, 'PostObserver::created');
        $part = T::withBody($part, $obs['symbol_id'], T::swap($obs['body'], 'logger()', "(new \\App\\Services\\SlugGenerator())->generate('x');\n        logger()"));
        $refs = array_map(static fn ($e) => $e['to'] . ':' . $e['kind'], Server::analyzeSymbol($part, $obs['symbol_id'])['refs']);
        T::true(in_array('sym_php_app_Services_SlugGenerator__SlugGenerator:Instantiates', $refs, true), 'out-of-slice class edge: ' . json_encode($refs));
        T::true(in_array('sym_php_app_Models_Post__Post:TypeRef', $refs, true), 'existing edge kept');
        // Validation never guesses about classes it cannot see: no false positive.
        T::eq([], T::validate($part, [$obs['symbol_id']]));
    },
    'unknown repo root: undefined-class checks stay silent instead of guessing' => function () {
        $snap = T::fixture();
        $obs = T::sym($snap, 'PostObserver::created');
        $snap = T::withBody($snap, $obs['symbol_id'], T::swap($obs['body'], 'logger()', "\\App\\Ghost::x();\n        logger()"));
        $saved = Server::$repoRoot;
        T::eq([], (new Sace\PhpAdapter\Validator(new Sace\PhpAdapter\View($snap, null)))->run([$obs['symbol_id']]));
        Server::$repoRoot = $saved;
    },
    'fresh process (restart, no import): namespaced function via use function outside the slice is not undefined' => function () {
        $root = T::repo([
            'app/Support/helpers.php' => "<?php\n\nnamespace App\\Support;\n\nfunction helper(int \$x): int\n{\n    return \$x;\n}\n",
            'app/Services/A.php' => "<?php\n\nnamespace App\\Services;\n\nuse function App\\Support\\helper;\n\nfinal class A\n{\n    public function run(): int\n    {\n        return helper(1);\n    }\n}\n",
        ]);
        $snap = slice(T::import($root), ['app/Services/A.php']);
        $a = T::sym($snap, 'A::run');
        [$resps] = sidecar([
            ['id' => 1, 'method' => 'validate_scoped', 'params' => ['snapshot' => $snap, 'to_check' => [$a['symbol_id']]]],
            ['id' => 2, 'method' => 'analyze_symbol', 'params' => ['snapshot' => $snap, 'symbol_id' => $a['symbol_id']]],
        ], ['SACE_REPO_ROOT' => $root]);
        T::eq([], $resps[0]['result']['diagnostics']);
        T::eq([['to' => 'App\\Support\\helper', 'kind' => 'Unresolved']], $resps[1]['result']['refs'], 'no guessed id, an Unresolved edge by name');
    },
    'fresh process: a GhostService reference is still rejected after a restart' => function () {
        $snap = slice(T::fixture(), ['app/Observers/PostObserver.php']);
        $obs = T::sym($snap, 'PostObserver::created');
        $snap = T::withBody($snap, $obs['symbol_id'], T::swap($obs['body'], 'logger()', "\\App\\Services\\GhostService::x();\n        logger()"));
        [$resps] = sidecar([['id' => 1, 'method' => 'validate_scoped', 'params' => ['snapshot' => $snap, 'to_check' => [$obs['symbol_id']]]]]);
        T::contains('undefined class App\\Services\\GhostService', T::messages($resps[0]['result']['diagnostics']));
    },
    'fresh process: classes only on disk (incl. inside an opaque file) get Unresolved edges, never guessed ids' => function () {
        $root = T::repo([
            'app/Legacy/Old.php' => "<?php\n\nnamespace App\\Legacy;\n\nclass Old {}\n?>\n",
            'app/Services/Uses.php' => "<?php\n\nnamespace App\\Services;\n\nfinal class Uses\n{\n    public function run(): \\App\\Legacy\\Old\n    {\n        return new \\App\\Legacy\\Old();\n    }\n}\n",
        ]);
        $full = T::import($root);
        T::eq('file', T::sym($full, '__file')['kind']);
        $snap = slice($full, ['app/Services/Uses.php']);
        $u = T::sym($snap, 'Uses::run');
        [$resps] = sidecar([
            ['id' => 1, 'method' => 'analyze_symbol', 'params' => ['snapshot' => $snap, 'symbol_id' => $u['symbol_id']]],
            ['id' => 2, 'method' => 'validate_scoped', 'params' => ['snapshot' => $snap, 'to_check' => [$u['symbol_id']]]],
        ], ['SACE_REPO_ROOT' => $root]);
        T::eq([['to' => 'App\\Legacy\\Old', 'kind' => 'Unresolved']], $resps[0]['result']['refs']);
        T::eq([], $resps[1]['result']['diagnostics']);
    },
    'a class created through SACE and never exported stays known across a restart' => function () {
        $scratch = T::tempDir('known');
        $snap = T::fixture();
        // Process 1 sees a snapshot holding the SACE-only class (create_symbol fallback id, not on disk).
        $cid = 'ctr_app_Services_TagService_php';
        $with = $snap;
        $with['containers'][$cid] = Sace\PhpAdapter\Model::finalizeContainer(['container_id' => $cid, 'language' => 'php', 'kind' => 'module', 'path_meta' => 'app/Services/TagService.php', 'members' => ['sym_TagService_abc'], 'dep_order' => [], 'external_imports' => [], 'ordering_sensitive' => false, 'order_ver' => 0]);
        $with['symbols']['sym_TagService_abc'] = Sace\PhpAdapter\Model::finalizeSymbol(['symbol_id' => 'sym_TagService_abc', 'alive' => true, 'language' => 'php', 'kind' => 'class', 'display_name' => 'TagService', 'namespace' => 'type', 'container_id' => $cid, 'parent_id' => null, 'visibility' => 'exported', 'body' => "class TagService\n{\n}", 'doc' => '', 'contract' => Sace\PhpAdapter\Model::contract("class TagService\n{\n}"), 'refs' => [], 'order_rank' => 0, 'body_commit' => '', 'meta_commit' => '', 'last_commit' => '', 'sym_ver' => 0]);
        [$r1] = sidecar([['id' => 1, 'method' => 'validate_scoped', 'params' => ['snapshot' => $with, 'to_check' => ['sym_TagService_abc']]]], ['SACE_PHP_SCRATCH_DIR' => $scratch]);
        T::eq([], $r1[0]['result']['diagnostics']);
        // Process 2 (restart) validates a slice that references it from outside.
        $part = slice($snap, ['app/Observers/PostObserver.php']);
        $obs = T::sym($part, 'PostObserver::created');
        $part = T::withBody($part, $obs['symbol_id'], T::swap($obs['body'], 'logger()', "new \\App\\Services\\TagService();\n        logger()"));
        [$r2] = sidecar([
            ['id' => 1, 'method' => 'validate_scoped', 'params' => ['snapshot' => $part, 'to_check' => [$obs['symbol_id']]]],
            ['id' => 2, 'method' => 'analyze_symbol', 'params' => ['snapshot' => $part, 'symbol_id' => $obs['symbol_id']]],
        ], ['SACE_PHP_SCRATCH_DIR' => $scratch]);
        T::eq([], $r2[0]['result']['diagnostics']);
        T::true(in_array(['to' => 'App\\Services\\TagService', 'kind' => 'Unresolved'], $r2[1]['result']['refs'], true), 'Unresolved, not a guessed id: ' . json_encode($r2[1]['result']['refs']));
    },
    'a domain route file analysed in a slice without bootstrap/app.php keeps its prefix (no stale contract)' => function () {
        $snap = T::fixture();
        Server::$repoRoot = realpath(T::FIXTURE);
        $route = T::sym($snap, '__stmt_1', 'app/Domains/ProjectAssets/routes.php');
        $part = slice($snap, ['app/Domains/ProjectAssets/routes.php', 'app/Domains/ProjectAssets/Http/Controllers/ProjectAssetController.php']);
        T::true(!isset($part['containers'][T::sym($snap, '__return', 'bootstrap/app.php')['container_id']]), 'bootstrap/app.php is not in the slice');
        $a = Server::analyzeSymbol($part, $route['symbol_id']);
        T::eq($route['contract'], $a['contract']);
        T::eq($route['refs'], $a['refs']);
        T::eq([], T::validate($part, [$route['symbol_id']]));
    },
    'fresh process (restart): route prefixes are re-learned from disk, so slices keep the same contracts' => function () {
        $snap = T::fixture();
        $route = T::sym($snap, '__stmt_1', 'app/Domains/PhoneSync/routes/api.php');
        $part = slice($snap, ['app/Domains/PhoneSync/routes/api.php']);
        [$resps] = sidecar([
            ['id' => 1, 'method' => 'analyze_symbol', 'params' => ['snapshot' => $part, 'symbol_id' => $route['symbol_id']]],
            ['id' => 2, 'method' => 'validate_scoped', 'params' => ['snapshot' => $part, 'to_check' => [$route['symbol_id']]]],
        ], ['SACE_REPO_ROOT' => realpath(T::FIXTURE)]);
        T::eq($route['contract']['surface'], $resps[0]['result']['contract']['surface']);
        T::contains('POST /api/phone-sync/devices/{device}/sync', $resps[0]['result']['contract']['surface']);
        T::eq([], $resps[1]['result']['diagnostics']);
    },
    'a method arriving without its class shell (projection slice) still resolves by its Class::method name' => function () {
        $snap = T::fixture();
        Server::$repoRoot = realpath(T::FIXTURE);
        $pub = T::sym($snap, 'PostService::publish');
        $store = T::sym($snap, 'PostController::store');
        // Only the edited container plus the bare target symbol, as slice_for_project sends it.
        $part = slice($snap, ['app/Http/Controllers/PostController.php']);
        $part['containers'][$pub['container_id']] = $snap['containers'][$pub['container_id']];
        $part['symbols'][$pub['symbol_id']] = $pub;
        $view = new Sace\PhpAdapter\View($part, Server::$repoRoot);
        T::eq($pub['symbol_id'], $view->index()['methods']['app\\services\\postservice::publish'] ?? null);
        T::eq($store['refs'], Server::analyzeSymbol($part, $store['symbol_id'])['refs']);
    },
];
