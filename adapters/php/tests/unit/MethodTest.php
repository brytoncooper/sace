<?php

declare(strict_types=1);

use Sace\PhpAdapter\Importer;
use Sace\PhpAdapter\Layout;
use Sace\PhpAdapter\Model;
use Sace\PhpAdapter\Server;
use Sace\PhpAdapter\View;

/** Layout round trip of one source (split, then join). */
function methodRoundTrip(string $src): array
{
    $l = Layout::split($src);
    $members = array_map(static fn ($m) => ['symbol_id' => null, 'body' => $m['text'], 'kind' => $m['kind']], $l['members']);
    return [$l, Layout::join($l['header'], $members, null)['text']];
}

/** Engine-like create: a new symbol in `$cid` placed right after `$after`, later ranks shifted. */
function withNewSymbol(array $snap, string $cid, string $after, array $fields): array
{
    $rank = $snap['symbols'][$after]['order_rank'];
    foreach ($snap['symbols'] as $sid => $sv) {
        if ($sv['container_id'] === $cid && $sv['order_rank'] > $rank) {
            $snap['symbols'][$sid]['order_rank']++;
        }
    }
    $sid = $fields['symbol_id'];
    $snap['symbols'][$sid] = Model::finalizeSymbol($fields + [
        'alive' => true, 'language' => 'php', 'namespace' => 'value', 'container_id' => $cid, 'parent_id' => null,
        'visibility' => 'exported', 'doc' => '', 'contract' => Model::contract(''), 'refs' => [], 'order_rank' => $rank + 1,
        'body_commit' => '', 'meta_commit' => '', 'last_commit' => '', 'sym_ver' => 0,
    ]);
    $snap['containers'][$cid]['members'][] = $sid;
    return $snap;
}

return [
    'methods are first-class symbols: kind, Class::method name, parent_id, ids, visibility, doc' => function () {
        $snap = T::fixture();
        $m = T::sym($snap, 'PostService::createDraft');
        T::eq('sym_php_app_Services_PostService__PostService__createDraft', $m['symbol_id']);
        T::eq(['method', 'value', 'exported', 'sym_php_app_Services_PostService__PostService'], [$m['kind'], $m['namespace'], $m['visibility'], $m['parent_id']]);
        T::eq('Create a draft post for the author.', $m['doc']);
        T::true(str_starts_with($m['body'], "    /**\n     * Create a draft post for the author.\n     */\n    public function createDraft("), 'PHPDoc and indentation stay in the method body');
        T::eq('private', T::sym($snap, 'Post::casts')['visibility'], 'protected method');
        T::eq('sym_php_app_Http_Controllers_PostController__PostController____construct', T::sym($snap, 'PostController::__construct')['symbol_id']);
        foreach (['PublishesPosts::publish', 'HasSlug::bootHasSlug', 'PostStatus::label', 'ProjectAssetController::index', 'ListProjectAssets::handle', 'PublishPost::handle'] as $name) {
            T::eq('method', T::sym($snap, $name)['kind'], $name);
        }
        $shell = T::sym($snap, 'PostController');
        T::eq('class', $shell['kind']);
        T::true(str_ends_with($shell['body'], "{\n}"), 'controller shell is the header plus its closing brace: ' . T::show($shell['body']));
        $ctr = $snap['containers'][$shell['container_id']];
        $order = array_map(static fn ($sid) => $snap['symbols'][$sid]['display_name'], $ctr['members']);
        T::eq(['PostController', 'PostController::__construct', 'PostController::index', 'PostController::store', 'PostController::show', 'PostController::publish', 'PostController::destroy'], $order, 'members in file order');
        $model = T::sym($snap, 'Post')['body'];
        T::contains("    use HasFactory, SoftDeletes;\n    use HasSlug;\n\n    protected \$fillable", $model, 'traits and properties stay in the shell');
        T::contains('#[ObservedBy([PostObserver::class])]', $model);
        T::contains("case Published = 'published';", T::sym($snap, 'PostStatus')['body'], 'enum cases stay in the shell');
    },
    'byte-for-byte round trip: attributes, PHPDoc, odd gaps, interleaving, comments, CRLF, one-liners' => function () {
        $cases = [
            'attributes and doc' => "<?php\n\nnamespace App;\n\n#[A]\nfinal class X extends Y implements Z\n{\n    use T; // trailing on use\n\n    public const A = 1;\n\n    /**\n     * Doc.\n     */\n    #[Override]\n    #[Route('/x', methods: ['GET'])]\n    public function a(): void {} // after a\n\n\n    protected static function b(int \$x = [1][0]): int\n    {\n        return \$x;\n    }\n    private function c() {}\n\n    // a closing comment\n}\n",
            'no members before methods' => "<?php\nclass A\n{\n    public function a() {}\n}\n",
            'blank line after brace and before closing' => "<?php\nclass A\n{\n\n    public function a() {}\n\n}\n",
            'brace comment' => "<?php\nclass A\n{ // note\n    public function a() {}\n}\n",
            'interleaved property after a method' => "<?php\nclass A\n{\n    public function early() {}\n\n    private int \$p = 1;\n\n    public function late() {}\n}\n",
            'interface' => "<?php\ninterface I\n{\n    const X = 1;\n\n    public function a(int \$x): int;\n\n    public function b(): void;\n}\n",
            'abstract and trait' => "<?php\nabstract class A\n{\n    abstract protected function a(): void;\n}\n\ntrait T\n{\n    public function t() { return \$this; }\n}\n",
            'enum' => "<?php\nenum E: string\n{\n    case A = 'a';\n    case B = 'b';\n\n    public function label(): string\n    {\n        return match (\$this) {\n            self::A => 'A',\n            self::B => 'B',\n        };\n    }\n}\n",
            'crlf' => "<?php\r\nclass A\r\n{\r\n    public \$x;\r\n\r\n    public function a()\r\n    {\r\n    }\r\n\r\n    public function b()\r\n    {\r\n    }\r\n}\r\n",
            'one-liner' => "<?php\nclass A { public function a() {} }\n",
            'tabs' => "<?php\nclass A\n{\n\tpublic function a()\n\t{\n\t\treturn 1;\n\t}\n\n\tpublic function b() {}\n}\n",
            'two classes and a function' => "<?php\nclass A\n{\n    public function a() {}\n}\n\nclass B\n{\n    public function b() {}\n}\n\nfunction f() {}\n",
            'heredoc in a method' => "<?php\nclass A\n{\n    public function a(): string\n    {\n        return <<<SQL\n            select 1\n        SQL;\n    }\n}\n",
            'no final newline' => "<?php\nclass A\n{\n    public function a() {}\n}",
            'anonymous migration' => "<?php\n\nuse Illuminate\\Database\\Migrations\\Migration;\n\nreturn new class extends Migration\n{\n    public function up(): void\n    {\n    }\n};\n",
            'legacy inline html' => "<?php\nclass A { public function a() {} }\n?>\n<p>hi</p>\n",
        ];
        foreach ($cases as $label => $src) {
            [$l, $text] = methodRoundTrip($src);
            $want = str_ends_with($src, "\n") ? $src : $src . "\n";
            T::eq($want, $text, $label);
        }
        [$l] = methodRoundTrip($cases['attributes and doc']);
        T::eq(['class', 'method', 'method', 'method'], array_column($l['members'], 'kind'));
        T::true(str_starts_with($l['members'][1]['text'], "    /**\n     * Doc.\n     */\n    #[Override]"), 'doc + attributes lead the method');
        T::true(str_ends_with($l['members'][1]['text'], "// after a\n\n\n"), 'same-line comment and the extra blank line stay with a()');
        T::contains('// a closing comment', $l['members'][3]['text']);
        T::true(str_contains($l['members'][0]['text'], '// trailing on use'), 'comment on the trait line stays in the shell');
        [$l] = methodRoundTrip($cases['interleaved property after a method']);
        T::eq(['class', 'method'], array_column($l['members'], 'kind'), 'only methods after the last property split');
        T::contains('function early', $l['members'][0]['text']);
        [$l] = methodRoundTrip($cases['enum']);
        T::eq(['enum', 'method'], array_column($l['members'], 'kind'));
        [$l] = methodRoundTrip($cases['one-liner']);
        T::eq(['class', 'method'], array_column($l['members'], 'kind'), 'one-liners split too');
        T::eq(['class A { }', 'public function a() {} '], array_column($l['members'], 'text'));
        [$l] = methodRoundTrip("<?php\nclass A {public function a() {}}\n");
        T::eq(['class'], array_column($l['members'], 'kind'), 'a class that cannot be split losslessly stays whole');
        [$l] = methodRoundTrip($cases['anonymous migration']);
        T::eq(['anonymous_class'], array_column($l['members'], 'kind'), 'migration methods stay in the anonymous class');
        T::eq(true, Layout::split($cases['legacy inline html'])['opaque']);
    },
    'every fixture file splits into methods and still projects byte for byte through the snapshot' => function () {
        $snap = T::fixture();
        $view = new View($snap, realpath(T::FIXTURE));
        $methods = 0;
        foreach ($snap['containers'] as $cid => $c) {
            T::eq((string) file_get_contents(T::FIXTURE . '/' . $c['path_meta']), $view->project($cid)['text'], $c['path_meta']);
            foreach ($c['members'] as $sid) {
                $methods += $snap['symbols'][$sid]['kind'] === 'method' ? 1 : 0;
            }
        }
        T::true($methods >= 30, "fixture has method symbols ({$methods})");
    },
    'method-level edges and callers: route -> controller method, controller method -> service method' => function () {
        $snap = T::fixture();
        $idx = T::sym($snap, 'PostController::index')['symbol_id'];
        $store = T::sym($snap, 'PostController::store')['symbol_id'];
        $pub = T::sym($snap, 'PostService::publish')['symbol_id'];
        $routes = Server::impacted($snap, $idx);
        T::true(in_array('sym_php_routes_api____stmt_3', $routes, true) && in_array('sym_php_routes_api____stmt_4', $routes, true), 'routes depend on PostController::index: ' . T::show($routes));
        $callers = Server::impacted($snap, $pub);
        foreach ([$store, T::sym($snap, 'PostController::publish')['symbol_id'], T::sym($snap, 'PublishPost::handle')['symbol_id']] as $want) {
            T::true(in_array($want, $callers, true), "caller of PostService::publish: {$want}");
        }
        T::true(!in_array(T::sym($snap, 'PostController::index')['symbol_id'], $callers, true), 'index does not call publish');
        $edges = T::edges(T::sym($snap, 'ProjectAssetController::index'));
        T::true(in_array('app_Domains_ProjectAssets_Actions_ListProjectAssets__ListProjectAssets__handle:Calls', $edges, true), 'typed parameter call -> ListProjectAssets::handle');
        T::true(in_array('app_Domains_ProjectAssets_Actions_ListProjectAssets__ListProjectAssets:TypeRef', $edges, true), 'and the class TypeRef');
        // Interface-typed receivers reach the interface method; `new X` reaches X::__construct.
        $root = T::repo([
            'app/Contracts/Pub.php' => "<?php\n\nnamespace App\\Contracts;\n\ninterface Pub\n{\n    public function go(): void;\n}\n",
            'app/Svc.php' => "<?php\n\nnamespace App;\n\nuse App\\Contracts\\Pub;\n\nclass Svc\n{\n    public function __construct(int \$n)\n    {\n    }\n\n    public static function make(): self\n    {\n        return new self(1);\n    }\n\n    public function run(Pub \$p): void\n    {\n        \$p->go();\n        \$s = new Svc(2);\n        Svc::make();\n        \$this->helper();\n    }\n\n    private function helper(): void\n    {\n    }\n}\n",
        ]);
        $s2 = T::import($root);
        $run = T::edges(T::sym($s2, 'Svc::run'));
        foreach (['app_Contracts_Pub__Pub__go:Calls', 'app_Svc__Svc____construct:Calls', 'app_Svc__Svc__make:Calls', 'app_Svc__Svc__helper:Calls'] as $want) {
            T::true(in_array($want, $run, true), "{$want} in " . T::show($run));
        }
        T::true(in_array('app_Svc__Svc____construct:Calls', T::edges(T::sym($s2, 'Svc::make')), true), 'new self(..) -> own constructor');
    },
    'write_symbol on a method replaces just that method, re-extracts refs and validates' => function () {
        $snap = T::fixture();
        Server::$repoRoot = realpath(T::FIXTURE);
        $idx = T::sym($snap, 'PostController::index');
        $body = T::swap($idx['body'], 'return response()->json($posts);', "return response()->json(\$this->posts->publish(\$posts->first()));");
        T::eq([], T::stage($snap, $idx['symbol_id'], $body));
        $a = Server::analyzeSymbol(T::withBody($snap, $idx['symbol_id'], $body), $idx['symbol_id']);
        T::true(in_array(['to' => 'sym_php_app_Services_PostService__PostService__publish', 'kind' => 'Calls'], $a['refs'], true), 'new call edge: ' . T::show($a['refs']));
        T::eq("public function index(\\Illuminate\\Http\\Request \$request): \\Illuminate\\Http\\JsonResponse;", $a['contract']['surface']);
        $file = (new View(T::withBody($snap, $idx['symbol_id'], $body), Server::$repoRoot))->project($idx['container_id'])['text'];
        T::eq(T::swap((string) file_get_contents(T::FIXTURE . '/app/Http/Controllers/PostController.php'), 'return response()->json($posts);', "return response()->json(\$this->posts->publish(\$posts->first()));"), $file, 'only that method changed');
        // A method body must keep declaring exactly that one method.
        $d = T::stage($snap, $idx['symbol_id'], str_replace('function index(', 'function listing(', $idx['body']));
        T::contains('method symbol `PostController::index` must declare exactly one method `index`', T::messages($d));
        $d = T::stage($snap, $idx['symbol_id'], T::swap($idx['body'], '$posts = Post::query()', '$posts = Post::query(;'));
        T::eq(1, count($d), T::messages($d));
        T::eq(3, $d[0]['line'], 'syntax error line counted inside the method body');
    },
    'parallel edits to two methods of one class: separate ids, each lands, neither disturbs the other' => function () {
        $snap = T::fixture();
        $idx = T::sym($snap, 'PostController::index');
        $store = T::sym($snap, 'PostController::store');
        T::true($idx['symbol_id'] !== $store['symbol_id'], 'different symbol ids');
        $a = T::withBody($snap, $idx['symbol_id'], T::swap($idx['body'], "'per_page', 15", "'per_page', 20"));
        $b = T::withBody($snap, $store['symbol_id'], T::swap($store['body'], ', 201);', ', 202);'));
        T::eq($snap['symbols'][$store['symbol_id']]['version_hash'], $a['symbols'][$store['symbol_id']]['version_hash'], 'edit A leaves store untouched');
        T::eq($snap['symbols'][$idx['symbol_id']]['version_hash'], $b['symbols'][$idx['symbol_id']]['version_hash'], 'edit B leaves index untouched');
        T::eq($snap['containers'], $a['containers'], 'no container write');
        $merged = $a;
        $merged['symbols'][$store['symbol_id']] = $b['symbols'][$store['symbol_id']];
        $text = (new View($merged, realpath(T::FIXTURE)))->project($idx['container_id'])['text'];
        T::contains("'per_page', 20", $text);
        T::contains(', 202);', $text);
        T::eq([], T::validate($merged, [$idx['symbol_id'], $store['symbol_id']]));
    },
    'create_symbol of a bare method: parse_symbol, importer-scheme id, placement inside the class' => function () {
        $body = "    /**\n     * Count posts.\n     */\n    public function count(): JsonResponse\n    {\n        return response()->json(['count' => Post::query()->count()]);\n    }";
        $p = Server::parseSymbol($body);
        T::eq([true, 'method', 'value', 'count', 'exported', 'Count posts.'], [$p['ok'], $p['kind'], $p['namespace'], $p['display_name'], $p['visibility'], $p['doc']]);
        T::eq('public function count(): \\JsonResponse;', $p['contract']['surface'], 'no file header: names stay as written');
        T::eq('private', Server::parseSymbol("protected function x(): void {}")['visibility']);
        $bad = Server::parseSymbol("    public function x(\n    {\n    }");
        T::eq(false, $bad['ok']);
        T::true($bad['syntax_error']['line'] >= 1 && $bad['syntax_error']['line'] <= 3, 'line inside the body: ' . T::show($bad));
        // `create_symbol` derives the id by importing the bare body into a scratch root.
        $scratch = T::tempDir('bare-method');
        @mkdir($scratch . '/app/Http/Controllers', 0777, true);
        file_put_contents($scratch . '/app/Http/Controllers/PostController.php', $body);
        $ids = array_keys(Importer::importFiles($scratch, ['app/Http/Controllers/PostController.php'])['symbols']);
        T::eq(['sym_php_app_Http_Controllers_PostController__PostController__count'], $ids);
        // Placed after PostController::index (no parent_id, as the engine stages it).
        $snap = T::fixture();
        Server::$repoRoot = realpath(T::FIXTURE);
        $idx = T::sym($snap, 'PostController::index');
        $snap = withNewSymbol($snap, $idx['container_id'], $idx['symbol_id'], ['symbol_id' => $ids[0], 'kind' => 'method', 'display_name' => 'count', 'body' => $body]);
        $a = Server::analyzeSymbol($snap, $ids[0]);
        T::eq('public function count(): \\Illuminate\\Http\\JsonResponse;', $a['contract']['surface']);
        T::true(in_array(['to' => 'sym_php_app_Models_Post__Post', 'kind' => 'Calls'], $a['refs'], true), 'resolved against the file header');
        $snap['symbols'][$ids[0]]['refs'] = $a['refs'];
        $snap['symbols'][$ids[0]]['contract'] = $a['contract'];
        $snap['symbols'][$ids[0]] = Model::finalizeSymbol($snap['symbols'][$ids[0]]);
        T::eq([], T::validate($snap, [$ids[0]]));
        $text = (new View($snap, Server::$repoRoot))->project($idx['container_id'])['text'];
        T::contains("        return response()->json(\$posts);\n    }\n\n" . $body . "\n\n    public function store(", $text);
        // Appended at the end of the container, it still lands inside the (last) class.
        $snap2 = T::fixture();
        $last = T::sym($snap2, 'PostController::destroy');
        $snap2 = withNewSymbol($snap2, $last['container_id'], $last['symbol_id'], ['symbol_id' => 'sym_new', 'kind' => 'method', 'display_name' => 'count', 'body' => $body]);
        $text2 = (new View($snap2, Server::$repoRoot))->project($last['container_id'])['text'];
        T::true(str_ends_with($text2, $body . "\n}\n"), 'inside the closing brace: ' . T::show(substr($text2, -200)));
    },
    'delete_symbol on a method drops it; the class and the other methods stay byte-identical' => function () {
        $snap = T::fixture();
        $show = T::sym($snap, 'PostController::show');
        $snap['symbols'][$show['symbol_id']]['alive'] = false;
        $text = (new View($snap, realpath(T::FIXTURE)))->project($show['container_id'])['text'];
        $orig = (string) file_get_contents(T::FIXTURE . '/app/Http/Controllers/PostController.php');
        T::eq(T::swap($orig, $show['body'] . "\n\n", ''), $text);
        T::eq([], T::validate($snap, [T::sym($snap, 'PostController')['symbol_id']]));
    },
    'writing the class shell keeps its methods; deleting the shell orphans them (rejected)' => function () {
        $snap = T::fixture();
        $shell = T::sym($snap, 'PostService');
        $body = T::swap($shell['body'], "{\n", "{\n    public const VERSION = 2;\n");
        T::eq([], T::stage($snap, $shell['symbol_id'], $body));
        $text = (new View(T::withBody($snap, $shell['symbol_id'], $body), realpath(T::FIXTURE)))->project($shell['container_id'])['text'];
        T::contains("{\n    public const VERSION = 2;\n    public function __construct(", $text);
        T::contains('public function publish(Post $post', $text);
        $gone = $snap;
        $gone['symbols'][$shell['symbol_id']]['alive'] = false;
        // The engine re-validates the shell's children (parent_id) when the shell changes.
        $children = Server::impacted($snap, $shell['symbol_id']);
        T::true(in_array(T::sym($snap, 'PostService::publish')['symbol_id'], $children, true), 'children are impacted');
        T::contains('syntax error', T::messages(T::validate($gone, $children)));
    },
    'a private property type change in the shell changes its contract (sibling methods re-validate)' => function () {
        $root = T::repo([
            'app/A.php' => "<?php\n\nnamespace App;\n\nclass A\n{\n    private B \$b;\n\n    public function run(): void\n    {\n        \$this->b->go();\n    }\n}\n",
            'app/B.php' => "<?php\n\nnamespace App;\n\nclass B\n{\n    public function go(): void\n    {\n    }\n}\n",
        ]);
        $snap = T::import($root);
        $a = T::sym($snap, 'A');
        T::contains('private \\App\\B $b;', $a['contract']['surface']);
        T::eq('sym_php_app_A__A', T::sym($snap, 'A::run')['parent_id']);
        T::true(in_array(T::sym($snap, 'A::run')['symbol_id'], Server::impacted($snap, $a['symbol_id']), true), 'impacted(A) has A::run (ChildOf)');
    },
];
