<?php

declare(strict_types=1);

use Sace\PhpAdapter\CodeWalker;
use Sace\PhpAdapter\Parsing;
use Sace\PhpAdapter\Server;

/** `invoke_call` facts of one parsed source, as `fqcn::method` strings. */
function invokeFacts(string $src): array
{
    $parsed = Parsing::parseResolved($src);
    $facts = CodeWalker::run($parsed['stmts'], static fn (string $fqcn) => null)->facts;
    $out = [];
    foreach ($facts as $f) {
        if ($f['type'] === 'invoke_call') {
            $out[] = $f['fqcn'] . '::' . $f['method'];
        }
    }
    return $out;
}

/** A Laravel-style repo whose controller calls invokable actions in every typed way. */
function invokableRepo(): array
{
    $root = T::repo([
        'app/Domains/Assets/Actions/ListAssets.php' => "<?php\n\nnamespace App\\Domains\\Assets\\Actions;\n\nfinal class ListAssets\n{\n    public function __invoke(int \$projectId): array\n    {\n        return [];\n    }\n}\n",
        'app/Domains/Assets/Actions/RecordGrants.php' => "<?php\n\nnamespace App\\Domains\\Assets\\Actions;\n\nfinal class RecordGrants\n{\n    public function __invoke(array \$grants): void\n    {\n    }\n}\n",
        'app/Domains/Assets/Http/AssetController.php' => "<?php\n\nnamespace App\\Domains\\Assets\\Http;\n\nuse App\\Domains\\Assets\\Actions\\ListAssets;\nuse App\\Domains\\Assets\\Actions\\RecordGrants;\n\nclass AssetController\n{\n    private RecordGrants \$grants;\n\n    public function __construct(private readonly ListAssets \$listAssets)\n    {\n        \$this->grants = new RecordGrants();\n    }\n\n    public function index(int \$projectId): array\n    {\n        return (\$this->listAssets)(\$projectId);\n    }\n\n    public function grant(RecordGrants \$recordGrants, array \$grants): void\n    {\n        \$recordGrants(\$grants);\n    }\n\n    public function locals(): void\n    {\n        \$action = new ListAssets();\n        \$action(1);\n        (new RecordGrants())([]);\n        (\$this->grants)([]);\n    }\n\n    public function untyped(\$fn, \\Closure \$cb): void\n    {\n        \$fn(1);\n        \$cb();\n        \$f = fn () => 1;\n        \$f();\n    }\n}\n",
    ]);
    return T::import($root);
}

return [
    'unit: calls through typed params, properties, locals and `new` record invoke_call facts' => function () {
        $src = "<?php\nnamespace App;\nuse App\\Actions\\Go;\nfunction f(Go \$go, \$untyped) {\n    \$go(1);\n    \$untyped(2);\n    \$local = new Go();\n    \$local();\n    (new Go)();\n    \$mixed = new Go();\n    \$mixed = 3;\n    \$mixed();\n    'strlen'('x');\n}\n";
        T::eq(['App\\Actions\\Go::__invoke', 'App\\Actions\\Go::__invoke', 'App\\Actions\\Go::__invoke'], invokeFacts($src));
        $cls = "<?php\nnamespace App;\nclass C {\n    public function __construct(private \\App\\Actions\\Go \$go) {}\n    public function run() { (\$this->go)(); \$this(); }\n}\n";
        $parsed = Parsing::parseResolved($cls);
        $info = static fn (string $fqcn) => strcasecmp($fqcn, 'App\\C') === 0 ? \Sace\PhpAdapter\ClassInfo::fromNode($parsed['stmts'][0]->stmts[0], 'App\\C') : null;
        $facts = array_values(array_filter(CodeWalker::run($parsed['stmts'], $info)->facts, static fn ($f) => $f['type'] === 'invoke_call'));
        T::eq(1, count($facts), 'promoted property call only; `$this()` is not typed');
        T::eq(['App\\Actions\\Go', ['App\\C', 'go']], [$facts[0]['fqcn'], $facts[0]['via_prop']]);
    },
    'integration: callers of ListAssets::__invoke / RecordGrants::__invoke include every typed invokable call' => function () {
        $snap = invokableRepo();
        $list = T::sym($snap, 'ListAssets::__invoke')['symbol_id'];
        $grants = T::sym($snap, 'RecordGrants::__invoke')['symbol_id'];
        $index = T::sym($snap, 'AssetController::index');
        T::true(in_array('app_Domains_Assets_Actions_ListAssets__ListAssets____invoke:Calls', T::edges($index), true), '($this->listAssets)(..) -> ListAssets::__invoke: ' . T::show(T::edges($index)));
        T::true(in_array('app_Domains_Assets_Http_AssetController__AssetController____construct:References', T::edges($index), true), 'promoted property owner is referenced');
        $grant = T::sym($snap, 'AssetController::grant');
        T::true(in_array('app_Domains_Assets_Actions_RecordGrants__RecordGrants____invoke:Calls', T::edges($grant), true), '$recordGrants(..) -> RecordGrants::__invoke: ' . T::show(T::edges($grant)));
        $locals = T::sym($snap, 'AssetController::locals')['symbol_id'];
        $listCallers = Server::impacted($snap, $list);
        $grantCallers = Server::impacted($snap, $grants);
        foreach ([$index['symbol_id'], $locals] as $want) {
            T::true(in_array($want, $listCallers, true), "caller of ListAssets::__invoke: {$want} in " . T::show($listCallers));
        }
        foreach ([$grant['symbol_id'], $locals] as $want) {
            T::true(in_array($want, $grantCallers, true), "caller of RecordGrants::__invoke: {$want} in " . T::show($grantCallers));
        }
        $untyped = T::sym($snap, 'AssetController::untyped')['symbol_id'];
        T::true(!in_array($untyped, $listCallers, true) && !in_array($untyped, $grantCallers, true), 'untyped and Closure calls link nothing');
        T::eq([], T::validate($snap, array_keys($snap['symbols'])), 'invokable calls are never diagnosed');
    },
    'unit: container lookups type invokable calls (app, resolve, app()->make, App::make), edge-only' => function () {
        $src = "<?php\nnamespace App;\nuse App\\Actions\\Go;\nuse Illuminate\\Support\\Facades\\App;\nfunction f() {\n    \$a = app(Go::class);\n    \$a(1);\n    app(Go::class)(2);\n    resolve(Go::class)(3);\n    app()->make(Go::class)(4);\n    App::make(Go::class)(5);\n    \$b = resolve(Go::class);\n    \$cb = function () use (\$b) { \$b(6); };\n    \$s = app('go');\n    \$s(7);\n    \$m = app(Go::class);\n    \$m = null;\n    \$m(8);\n}\n";
        T::eq(array_fill(0, 6, 'App\\Actions\\Go::__invoke'), invokeFacts($src));
        $methods = array_values(array_filter(
            CodeWalker::run(Parsing::parseResolved("<?php\nnamespace App;\nfunction g() { \$a = app(\\App\\Actions\\Go::class); \$a->run(); }\n")['stmts'], static fn () => null)->facts,
            static fn ($f) => $f['type'] === 'method_call',
        ));
        T::eq([], $methods, 'container-typed locals do not type ->method() calls (nothing new is validated)');
    },
    'integration: callers of an action resolved from the container' => function () {
        $root = T::repo([
            'app/Actions/ListAssetsAction.php' => "<?php\n\nnamespace App\\Actions;\n\nfinal class ListAssetsAction\n{\n    public function __invoke(): array\n    {\n        return [];\n    }\n}\n",
            'app/Http/Lists.php' => "<?php\n\nnamespace App\\Http;\n\nuse App\\Actions\\ListAssetsAction;\n\nclass Lists\n{\n    public function viaApp(): array\n    {\n        \$action = app(ListAssetsAction::class);\n        return \$action();\n    }\n\n    public function viaNew(): array\n    {\n        \$action = new ListAssetsAction();\n        return \$action();\n    }\n}\n",
        ]);
        $snap = T::import($root);
        $callers = Server::impacted($snap, T::sym($snap, 'ListAssetsAction::__invoke')['symbol_id']);
        foreach (['Lists::viaApp', 'Lists::viaNew'] as $name) {
            T::true(in_array(T::sym($snap, $name)['symbol_id'], $callers, true), "{$name} calls ListAssetsAction::__invoke: " . T::show($callers));
        }
        T::eq([], T::validate($snap, array_keys($snap['symbols'])));
    },
    'integration: an edited body gains the __invoke edge on restage' => function () {
        $snap = invokableRepo();
        $store = T::sym($snap, 'AssetController::untyped');
        $body = T::swap($store['body'], '$fn(1);', '$fn(1);' . "\n        \$a = new \\App\\Domains\\Assets\\Actions\\ListAssets();\n        \$a(2);");
        T::eq([], T::stage($snap, $store['symbol_id'], $body));
        $a = Server::analyzeSymbol(T::withBody($snap, $store['symbol_id'], $body), $store['symbol_id']);
        T::true(in_array(['to' => T::sym($snap, 'ListAssets::__invoke')['symbol_id'], 'kind' => 'Calls'], $a['refs'], true), 'new __invoke edge: ' . T::show($a['refs']));
    },
];
