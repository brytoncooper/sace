<?php

declare(strict_types=1);

use Sace\PhpAdapter\Composer;
use Sace\PhpAdapter\Server;

/*
 * Issue #10: `composer.json` / `composer.lock` / `bootstrap/app.php` edited on disk while the
 * sidecar runs take effect on the next RPC (through `Server::handle`, like the live sidecar), an
 * unchanged manifest is never re-read, and a corrupt one never fails a request.
 */
return [
    'a psr-4 namespace added to composer.json resolves on the next call without a restart' => function () {
        $root = T::repo([
            'app/Uses.php' => "<?php\n\nnamespace App;\n\nclass Uses\n{\n    public function make(): object\n    {\n        new \\Extra\\Widget();\n        return new \\Extra\\Missing();\n    }\n}\n",
            'extra/Widget.php' => "<?php\n\nnamespace Extra;\n\nclass Widget\n{\n}\n",
        ]);
        $snap = T::import($root);
        $real = (string) realpath($root);
        $method = T::sym($snap, 'Uses::make')['symbol_id'];
        $call = static fn (string $m, array $params) => Server::handle(['id' => 7, 'method' => $m, 'params' => ['snapshot' => $snap] + $params]);
        $undefined = static function () use ($call, $method): string {
            $resp = $call('validate_scoped', ['to_check' => [$method]]);
            T::true($resp['ok'], 'validate_scoped ok: ' . json_encode($resp));
            return T::messages($resp['result']['diagnostics']);
        };

        T::notContains('Extra\\Missing', $undefined(), 'Extra\\ is not a project namespace yet');
        T::eq(null, Composer::namespaceForPath(Composer::psr4($real), 'extra/Widget.php'));

        file_put_contents($root . '/composer.json', json_encode(['autoload' => ['psr-4' => ['App\\' => 'app/', 'Extra\\' => 'extra/']]], JSON_UNESCAPED_SLASHES | JSON_PRETTY_PRINT));

        $msgs = $undefined();
        T::contains('undefined class Extra\\Missing', $msgs, 'the new namespace is live');
        T::notContains('Extra\\Widget', $msgs, 'extra/Widget.php satisfies Extra\\Widget');
        $resp = $call('analyze_symbol', ['symbol_id' => $method]);
        T::true($resp['ok'], 'analyze_symbol ok');
        T::true(in_array(['to' => 'Extra\\Missing', 'kind' => 'Unresolved'], $resp['result']['refs'], true), 'Unresolved edge to Extra\\Missing: ' . json_encode($resp['result']['refs']));
        T::eq('Extra', Composer::namespaceForPath(Composer::psr4($real), 'extra/Widget.php'));
        T::eq(['extra/Widget.php'], Composer::candidatePaths(Composer::psr4($real), 'Extra\\Widget'));
    },
    'an unchanged composer.json is served from the cache without being re-read' => function () {
        $root = T::repo(['app/A.php' => "<?php\n\nnamespace App;\n\nclass A\n{\n    public function b(): \\App\\Ghost\n    {\n        return new \\App\\Ghost();\n    }\n}\n"]);
        $file = $root . '/composer.json';
        touch($file, time() - 60); // well before the fingerprint is taken: never "racily clean"
        $snap = T::import($root);
        $real = (string) realpath($root);
        $sid = T::sym($snap, 'A::b')['symbol_id'];
        $map = Composer::psr4($real);
        $reads = Composer::$reads;
        for ($i = 0; $i < 3; $i++) {
            $v = Server::handle(['id' => $i, 'method' => 'validate_scoped', 'params' => ['snapshot' => $snap, 'to_check' => [$sid]]]);
            T::true($v['ok'], 'validate_scoped ok');
            T::contains('undefined class App\\Ghost', T::messages($v['result']['diagnostics']));
            T::true(Server::handle(['id' => $i, 'method' => 'analyze_symbol', 'params' => ['snapshot' => $snap, 'symbol_id' => $sid]])['ok'], 'analyze_symbol ok');
        }
        T::eq(false, Composer::refreshIfChanged($real), 'nothing changed');
        T::eq($reads, Composer::$reads, 'fast path: stat only, no manifest re-read');
        T::eq($map, Composer::psr4($real));

        // A `touch` alone (same bytes, new mtime) is checked by content hash and keeps the cache.
        touch($file, time() - 30);
        T::eq(false, Composer::refreshIfChanged($real), 'touch is not a change');
        T::eq($reads + 1, Composer::$reads, 'one hash read for the changed stat');
        T::eq(false, Composer::refreshIfChanged($real), 'and the new stat is cached');
        T::eq($reads + 1, Composer::$reads, 'no further reads');
    },
    'a corrupt or half-written composer.json never fails a request and keeps the last good map' => function () {
        $root = T::repo([
            'app/Uses.php' => "<?php\n\nnamespace App;\n\nclass Uses\n{\n    public function make(): object\n    {\n        return new \\Extra\\Missing();\n    }\n}\n",
            'extra/Widget.php' => "<?php\n\nnamespace Extra;\n\nclass Widget\n{\n}\n",
        ]);
        $file = $root . '/composer.json';
        $snap = T::import($root);
        $real = (string) realpath($root);
        $sid = T::sym($snap, 'Uses::make')['symbol_id'];
        $validate = static function () use ($snap, $sid): string {
            $resp = Server::handle(['id' => 1, 'method' => 'validate_scoped', 'params' => ['snapshot' => $snap, 'to_check' => [$sid]]]);
            T::true($resp['ok'], 'validate_scoped ok: ' . json_encode($resp));
            return T::messages($resp['result']['diagnostics']);
        };
        $good = json_encode(['autoload' => ['psr-4' => ['App\\' => 'app/', 'Extra\\' => 'extra/']]], JSON_UNESCAPED_SLASHES | JSON_PRETTY_PRINT);
        file_put_contents($file, $good);
        T::contains('undefined class Extra\\Missing', $validate());
        $before = Composer::psr4($real);

        foreach (['{"autoload": {"psr-4": {"App\\\\": "ap', '', "\x00\xff not json"] as $corrupt) {
            file_put_contents($file, $corrupt);
            T::contains('undefined class Extra\\Missing', $validate(), 'last good map kept for ' . json_encode(bin2hex($corrupt)));
            T::eq($before, Composer::psr4($real));
            T::true(Server::handle(['id' => 2, 'method' => 'analyze_symbol', 'params' => ['snapshot' => $snap, 'symbol_id' => $sid]])['ok'], 'analyze_symbol ok');
        }

        // The completed write is picked up: Extra\ is gone again.
        file_put_contents($file, json_encode(['autoload' => ['psr-4' => ['App\\' => 'app/']]], JSON_UNESCAPED_SLASHES | JSON_PRETTY_PRINT));
        T::notContains('Extra\\Missing', $validate());
        T::true(!isset(Composer::psr4($real)['Extra\\']), 'Extra\\ dropped');

        // Deleting composer.json is a change too: no project namespaces left.
        unlink($file);
        T::eq([], Composer::psr4($real));
    },
    'a bootstrap/app.php apiPrefix edit refreshes route prefixes without a re-import' => function () {
        $header = "<?php\n\nuse App\\Http\\Controllers\\PostController;\nuse Illuminate\\Support\\Facades\\Route;\n\n";
        $bootstrap = static fn (string $prefix) => "<?php\n\nuse Illuminate\\Foundation\\Application;\n\nreturn Application::configure(basePath: dirname(__DIR__))\n    ->withRouting(\n        api: __DIR__.'/../routes/api.php',\n        apiPrefix: '{$prefix}',\n    )->create();\n";
        $root = T::repo([
            'app/Http/Controllers/PostController.php' => "<?php\n\nnamespace App\\Http\\Controllers;\n\nclass PostController\n{\n    public function index() {}\n}\n",
            'bootstrap/app.php' => $bootstrap('rest/v1'),
            'routes/api.php' => $header . "Route::get('/posts', [PostController::class, 'index']);\n",
        ]);
        $snap = T::import($root);
        $uris = static function () use ($snap): array {
            $resp = Server::handle(['id' => 3, 'method' => 'extract_routes', 'params' => ['snapshot' => $snap]]);
            T::true($resp['ok'], 'extract_routes ok: ' . json_encode($resp));
            return array_map(static fn ($r) => $r['method'] . ' ' . $r['uri'], $resp['result']['routes']);
        };
        T::true(in_array('GET /rest/v1/posts', $uris(), true), 'initial prefix');
        file_put_contents($root . '/bootstrap/app.php', $bootstrap('api/v2'));
        T::true(in_array('GET /api/v2/posts', $uris(), true), 'edited prefix is live: ' . json_encode($uris()));
    },
];
