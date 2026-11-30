<?php

declare(strict_types=1);

use Sace\PhpAdapter\Importer;
use Sace\PhpAdapter\Model;
use Sace\PhpAdapter\Mover;
use Sace\PhpAdapter\Server;
use Sace\PhpAdapter\View;

/** Move-plan helpers: plan a move on a temp repo, apply it like `move_containers` does, re-project. */
final class MoveKit
{
    public static function plan(string $root, array $moves): array
    {
        $snap = T::import($root);
        $plan = json_decode(Server::encode(['id' => 1, 'ok' => true, 'result' => Server::dispatch('plan_move_containers', ['snapshot' => $snap, 'moves' => $moves])]), true)['result'];
        return [$snap, $plan];
    }

    /** Apply `$plan` to `$snap` (path moves, headers, bodies) and return path => projected text. */
    public static function apply(array $snap, array $plan): array
    {
        $byPath = [];
        foreach ($snap['containers'] as $cid => $c) {
            $byPath[$c['path_meta']] = $cid;
        }
        $body = static function (array &$snap, array $rewrites): void {
            foreach ($rewrites as $w) {
                T::true(isset($snap['symbols'][$w['symbol_id']]), 'rewrite of unknown symbol ' . $w['symbol_id']);
                $snap['symbols'][$w['symbol_id']]['body'] = $w['body'];
            }
        };
        foreach ($plan['container_renames'] as $r) {
            $cid = $byPath[$r['from_path']];
            $snap['containers'][$cid]['path_meta'] = $r['to_path'];
            if ($r['external_imports'] !== null) {
                $snap['containers'][$cid]['external_imports'] = $r['external_imports'];
            }
            $body($snap, $r['symbol_rewrites']);
        }
        foreach ($plan['file_rewrites'] as $f) {
            $cid = $byPath[$f['path']];
            if ($f['external_imports'] !== null) {
                $snap['containers'][$cid]['external_imports'] = $f['external_imports'];
            }
            $body($snap, $f['symbol_rewrites']);
        }
        $view = new View($snap, Server::$repoRoot);
        $out = [];
        foreach ($snap['containers'] as $cid => $c) {
            $out[$c['path_meta']] = $view->project((string) $cid)['text'];
        }
        ksort($out);
        return $out;
    }

    /** Write `$files` to a fresh repo (same composer.json), re-import it and validate everything. */
    public static function reimportClean(array $files): array
    {
        $dir = T::repo($files);
        foreach ($files as $rel => $_) {
            exec(escapeshellarg(PHP_BINARY) . ' -l ' . escapeshellarg($dir . '/' . $rel) . ' 2>&1', $out, $code);
            T::eq(0, $code, "php -l {$rel}: " . implode("\n", $out));
        }
        $snap = T::import($dir);
        T::eq('', T::messages(T::validate($snap, array_keys($snap['symbols']))), 're-import validates clean');
        return $snap;
    }

    public static function imports(array $plan, string $path): ?array
    {
        foreach ($plan['container_renames'] as $r) {
            if ($r['to_path'] === $path || $r['from_path'] === $path) {
                return $r['external_imports'];
            }
        }
        foreach ($plan['file_rewrites'] as $f) {
            if ($f['path'] === $path) {
                return $f['external_imports'];
            }
        }
        return null;
    }
}

$blogFiles = static fn (): array => [
    'app/Models/Post.php' => "<?php\n\nnamespace App\\Models;\n\nuse Illuminate\\Database\\Eloquent\\Model;\n\n/**\n * @property Author \$author\n */\nclass Post extends Model\n{\n    public function author(): Author\n    {\n        return new Author();\n    }\n}\n",
    'app/Models/Author.php' => "<?php\n\nnamespace App\\Models;\n\nclass Author\n{\n    /** @return list<Post> */\n    public function posts(): array\n    {\n        return [new Post()];\n    }\n}\n",
    'app/Http/PostController.php' => "<?php\n\nnamespace App\\Http;\n\nuse App\\Models\\{Post, Author};\nuse App\\Models\\Post as P;\n\nfinal class PostController\n{\n    public function show(P \$p, Author \$a): Post\n    {\n        return \$p;\n    }\n}\n",
];

return [
    'single move: namespace from PSR-4, plain/aliased/group use rewrite + split, staying sibling gets a use' => function () use ($blogFiles) {
        $root = T::repo($blogFiles());
        [$snap, $plan] = MoveKit::plan($root, [['from_path' => 'app/Models/Post.php', 'to_path' => 'app/Domains/Blog/Models/Post.php']]);
        T::eq(1, count($plan['container_renames']));
        $r = $plan['container_renames'][0];
        T::eq('app/Domains/Blog/Models/Post.php', $r['to_path']);
        T::true(in_array('namespace App\\Domains\\Blog\\Models;', $r['external_imports'], true), 'new namespace: ' . T::show($r['external_imports']));
        // The moved file used `Author` (staying in App\Models) unqualified: it now needs a use line.
        T::true(in_array('use App\\Models\\Author;', $r['external_imports'], true), 'sibling import: ' . T::show($r['external_imports']));
        // Group use splits: the staying item keeps the old prefix, the moved one gets its own line.
        $ctl = MoveKit::imports($plan, 'app/Http/PostController.php');
        T::true(in_array('use App\\Models\\Author;', $ctl, true), 'group split keeps Author: ' . T::show($ctl));
        T::true(in_array('use App\\Domains\\Blog\\Models\\Post;', $ctl, true), 'moved group item: ' . T::show($ctl));
        T::true(in_array('use App\\Domains\\Blog\\Models\\Post as P;', $ctl, true), 'alias kept: ' . T::show($ctl));
        T::true(!in_array('use App\\Models\\{Post, Author};', $ctl, true), 'group gone');
        // Staying sibling Author used `Post` unqualified (same-namespace trap) -> gets `use`.
        T::eq(['use App\\Domains\\Blog\\Models\\Post;'], array_values(array_filter(MoveKit::imports($plan, 'app/Models/Author.php') ?? [], static fn ($l) => str_starts_with($l, 'use '))));
        $files = MoveKit::apply($snap, $plan);
        T::true(isset($files['app/Domains/Blog/Models/Post.php']) && !isset($files['app/Models/Post.php']), 'moved path');
        MoveKit::reimportClean($files);
    },

    'bulk 5-file cross-domain move is one plan, cross references between moved files resolve' => function () {
        $files = [
            'app/Billing/Invoice.php' => "<?php\n\nnamespace App\\Billing;\n\nclass Invoice\n{\n    public function lines(): InvoiceLine\n    {\n        return new InvoiceLine(new Money());\n    }\n}\n",
            'app/Billing/InvoiceLine.php' => "<?php\n\nnamespace App\\Billing;\n\nclass InvoiceLine\n{\n    public function __construct(public Money \$amount)\n    {\n    }\n}\n",
            'app/Billing/Money.php' => "<?php\n\nnamespace App\\Billing;\n\nfinal class Money\n{\n}\n",
            'app/Billing/TaxRule.php' => "<?php\n\nnamespace App\\Billing;\n\ninterface TaxRule\n{\n    public function apply(Money \$m): Money;\n}\n",
            'app/Shipping/Parcel.php' => "<?php\n\nnamespace App\\Shipping;\n\nuse App\\Billing\\Money;\n\nclass Parcel\n{\n    public function cost(): Money\n    {\n        return new Money();\n    }\n}\n",
            'app/Billing/Stays.php' => "<?php\n\nnamespace App\\Billing;\n\nclass Stays implements TaxRule\n{\n    public function apply(Money \$m): Money\n    {\n        return \$m;\n    }\n}\n",
            'app/Http/CheckoutController.php' => "<?php\n\nnamespace App\\Http;\n\nuse App\\Billing\\Invoice;\nuse App\\Shipping\\Parcel;\n\nclass CheckoutController\n{\n    public function __invoke(Invoice \$i, Parcel \$p, \\App\\Billing\\Money \$m): \\App\\Billing\\InvoiceLine\n    {\n        return \$i->lines();\n    }\n}\n",
        ];
        $root = T::repo($files);
        $moves = [
            ['from_path' => 'app/Billing/Invoice.php', 'to_path' => 'app/Domains/Finance/Invoice.php'],
            ['from_path' => 'app/Billing/InvoiceLine.php', 'to_path' => 'app/Domains/Finance/InvoiceLine.php'],
            ['from_path' => 'app/Billing/Money.php', 'to_path' => 'app/Domains/Finance/Values/Money.php'],
            ['from_path' => 'app/Billing/TaxRule.php', 'to_path' => 'app/Domains/Finance/TaxRule.php'],
            ['from_path' => 'app/Shipping/Parcel.php', 'to_path' => 'app/Domains/Logistics/Parcel.php'],
        ];
        [$snap, $plan] = MoveKit::plan($root, $moves);
        T::eq(5, count($plan['container_renames']));
        $out = MoveKit::apply($snap, $plan);
        $invoice = $out['app/Domains/Finance/Invoice.php'];
        T::contains('namespace App\\Domains\\Finance;', $invoice);
        T::contains('use App\\Domains\\Finance\\Values\\Money;', $invoice, 'moved sibling in another new namespace');
        T::notContains('use App\\Domains\\Finance\\InvoiceLine;', $invoice, 'same new namespace: no import');
        T::contains('use App\\Domains\\Finance\\Values\\Money;', $out['app/Domains/Logistics/Parcel.php']);
        T::contains('use App\\Domains\\Finance\\TaxRule;', $out['app/Billing/Stays.php']);
        T::contains('use App\\Domains\\Finance\\Values\\Money;', $out['app/Billing/Stays.php']);
        $ctl = $out['app/Http/CheckoutController.php'];
        T::contains('use App\\Domains\\Finance\\Invoice;', $ctl);
        T::contains('use App\\Domains\\Logistics\\Parcel;', $ctl);
        T::contains('\\App\\Domains\\Finance\\Values\\Money $m', $ctl, 'inline FQCN param');
        T::contains('): \\App\\Domains\\Finance\\InvoiceLine', $ctl, 'inline FQCN return type');
        MoveKit::reimportClean($out);
    },

    'directory move expands to every container under the prefix' => function () use ($blogFiles) {
        $root = T::repo($blogFiles());
        [$snap, $plan] = MoveKit::plan($root, [['from_path' => 'app/Models', 'to_path' => 'app/Domains/Blog/Models']]);
        T::eq(['app/Models/Author.php', 'app/Models/Post.php'], array_column($plan['container_renames'], 'from_path'));
        $out = MoveKit::apply($snap, $plan);
        // Both moved together: no cross imports needed between them.
        T::notContains('use App\\', $out['app/Domains/Blog/Models/Author.php']);
        MoveKit::reimportClean($out);
    },

    'destination sibling: an existing use of the moved class becomes redundant and is pruned' => function () {
        $root = T::repo([
            'app/Old/Foo.php' => "<?php\n\nnamespace App\\Old;\n\nclass Foo\n{\n}\n",
            'app/New/Bar.php' => "<?php\n\nnamespace App\\New;\n\nuse App\\Old\\Foo;\n\nclass Bar\n{\n    public function f(): Foo\n    {\n        return new Foo();\n    }\n}\n",
        ]);
        [$snap, $plan] = MoveKit::plan($root, [['from_path' => 'app/Old/Foo.php', 'to_path' => 'app/New/Foo.php']]);
        T::eq(['<?php', 'namespace App\\New;'], MoveKit::imports($plan, 'app/New/Bar.php'));
        MoveKit::reimportClean(MoveKit::apply($snap, $plan));
    },

    'PHPDoc, attributes, extends / implements / traits, route arrays and static strings are rewritten' => function () {
        $root = T::repo([
            'app/Old/Post.php' => "<?php\n\nnamespace App\\Old;\n\nclass Post\n{\n}\n",
            'app/Old/PostObserver.php' => "<?php\n\nnamespace App\\Old;\n\nclass PostObserver\n{\n}\n",
            'app/Old/Concerns/Tags.php' => "<?php\n\nnamespace App\\Old\\Concerns;\n\ntrait Tags\n{\n}\n",
            'app/Old/PostController.php' => "<?php\n\nnamespace App\\Old;\n\nclass PostController\n{\n    public function index(): void\n    {\n    }\n}\n",
            'app/Svc/Feed.php' => "<?php\n\nnamespace App\\Svc;\n\nuse Illuminate\\Support\\Collection;\n\n#[\\Attr(\\App\\Old\\PostObserver::class)]\nclass Feed extends \\App\\Old\\Post implements \\Countable\n{\n    use \\App\\Old\\Concerns\\Tags;\n\n    /**\n     * @param Collection<int, \\App\\Old\\Post> \$posts\n     * @return \\App\\Old\\Post|null\n     * @throws \\App\\Old\\PostObserver\n     */\n    public function first(\$posts): ?\\App\\Old\\Post\n    {\n        \$a = 'App\\Old\\Post';\n        \$b = \"App\\\\Old\\\\Post\";\n        \$c = 'App\\Old\\PostController@index';\n        \$d = [\\App\\Old\\PostController::class, 'index'];\n        \$e = 'App\\Old\\PostScope';\n        return \$posts->first();\n    }\n\n    public function count(): int\n    {\n        return 0;\n    }\n}\n",
            'routes/web.php' => "<?php\n\nuse App\\Old\\PostController;\n\nRoute::get('/', [PostController::class, 'index']);\nRoute::get('/x', 'App\\Old\\PostController@index');\n",
        ]);
        [$snap, $plan] = MoveKit::plan($root, [['from_path' => 'app/Old', 'to_path' => 'app/Blog']]);
        $out = MoveKit::apply($snap, $plan);
        $feed = $out['app/Svc/Feed.php'];
        foreach ([
            '#[\\Attr(\\App\\Blog\\PostObserver::class)]',
            'class Feed extends \\App\\Blog\\Post implements \\Countable',
            'use \\App\\Blog\\Concerns\\Tags;',
            '@param Collection<int, \\App\\Blog\\Post> $posts',
            '@return \\App\\Blog\\Post|null',
            '@throws \\App\\Blog\\PostObserver',
            '): ?\\App\\Blog\\Post',
            "\$a = 'App\\Blog\\Post';",
            "\$b = \"App\\\\Blog\\\\Post\";",
            "\$c = 'App\\Blog\\PostController@index';",
            "\$d = [\\App\\Blog\\PostController::class, 'index'];",
            "\$e = 'App\\Old\\PostScope';",
        ] as $needle) {
            T::contains($needle, $feed);
        }
        T::contains('use App\\Blog\\PostController;', $out['routes/web.php']);
        T::contains("'App\\Blog\\PostController@index'", $out['routes/web.php']);
        MoveKit::reimportClean($out);
    },

    'unqualified PHPDoc-only reference to a moved same-namespace class gets a use line' => function () {
        $root = T::repo([
            'app/Models/Tag.php' => "<?php\n\nnamespace App\\Models;\n\nclass Tag\n{\n}\n",
            'app/Models/Post.php' => "<?php\n\nnamespace App\\Models;\n\n/**\n * A post. Tag words in prose stay.\n *\n * @property Tag \$tag\n */\nclass Post\n{\n}\n",
        ]);
        [$snap, $plan] = MoveKit::plan($root, [['from_path' => 'app/Models/Tag.php', 'to_path' => 'app/Taxonomy/Tag.php']]);
        T::true(in_array('use App\\Taxonomy\\Tag;', MoveKit::imports($plan, 'app/Models/Post.php') ?? [], true), T::show($plan['file_rewrites']));
        MoveKit::reimportClean(MoveKit::apply($snap, $plan));
    },

    'Blade @use / @inject / static references are reported as external file edits' => function () {
        $root = T::repo([
            'app/Old/Stats.php' => "<?php\n\nnamespace App\\Old;\n\nclass Stats\n{\n    public static function total(): int\n    {\n        return 1;\n    }\n}\n",
            'resources/views/dash.blade.php' => "@use('App\\Old\\Stats')\n@inject('stats', 'App\\Old\\Stats')\n<p>{{ \\App\\Old\\Stats::total() }}</p>\n<p>{{ \\App\\Old\\StatsHelper::x() }}</p>\n",
        ]);
        [, $plan] = MoveKit::plan($root, [['from_path' => 'app/Old/Stats.php', 'to_path' => 'app/Metrics/Stats.php']]);
        $edits = $plan['external_file_edits'];
        T::eq([1, 2, 3], array_column($edits, 'line'), T::show($edits));
        T::eq("@use('App\\Metrics\\Stats')", $edits[0]['after']);
        T::contains('@use', $edits[0]['reason']);
        T::eq("@inject('stats', 'App\\Metrics\\Stats')", $edits[1]['after']);
        T::contains('@inject', $edits[1]['reason']);
        T::eq('<p>{{ \\App\\Metrics\\Stats::total() }}</p>', $edits[2]['after']);
        T::eq('resources/views/dash.blade.php', $edits[0]['path']);
    },

    'dynamic namespace concatenation, interpolation and sprintf are flagged with path, line and snippet' => function () {
        $root = T::repo([
            'app/Domains/Old/Handler.php' => "<?php\n\nnamespace App\\Domains\\Old;\n\nclass Handler\n{\n}\n",
            'app/Svc/Resolver.php' => "<?php\n\nnamespace App\\Svc;\n\nclass Resolver\n{\n    public function make(string \$name): object\n    {\n        \$a = 'App\\\\Domains\\\\Old\\\\' . \$name;\n        \$b = \"App\\\\Domains\\\\Old\\\\{\$name}\";\n        \$c = sprintf('App\\\\Domains\\\\Old\\\\%s', \$name);\n        \$d = 'App\\\\Other\\\\' . \$name;\n        return new \$a();\n    }\n}\n",
        ]);
        [, $plan] = MoveKit::plan($root, [['from_path' => 'app/Domains/Old/Handler.php', 'to_path' => 'app/Domains/Fresh/Handler.php']]);
        $w = $plan['dynamic_string_warnings'];
        T::eq(3, count($w), T::show($w));
        T::eq('app/Svc/Resolver.php', $w[0]['path']);
        T::eq([9, 10, 11], array_column($w, 'line'));
        T::contains("'App\\\\Domains\\\\Old\\\\' . \$name", $w[0]['snippet']);
        T::contains('App\\Domains\\Old\\', $w[0]['reason']);
        T::contains('App\\Domains\\Old -> App\\Domains\\Fresh', $w[0]['reason']);
    },

    'Eloquent model: warned without a morph map, not with Relation::enforceMorphMap; jobs and notifications always warned' => function () {
        $files = [
            'app/Models/Post.php' => "<?php\n\nnamespace App\\Models;\n\nuse Illuminate\\Database\\Eloquent\\Model;\n\nclass Post extends Model\n{\n    public function comments()\n    {\n        return \$this->morphMany(Comment::class, 'commentable');\n    }\n}\n",
            'app/Models/Comment.php' => "<?php\n\nnamespace App\\Models;\n\nclass Comment extends BaseModel\n{\n}\n",
            'app/Models/BaseModel.php' => "<?php\n\nnamespace App\\Models;\n\nabstract class BaseModel extends \\Illuminate\\Database\\Eloquent\\Model\n{\n}\n",
            'app/Jobs/SendDigest.php' => "<?php\n\nnamespace App\\Jobs;\n\nuse Illuminate\\Contracts\\Queue\\ShouldQueue;\n\nclass SendDigest implements ShouldQueue\n{\n}\n",
            'app/Notifications/Welcome.php' => "<?php\n\nnamespace App\\Notifications;\n\nuse Illuminate\\Notifications\\Notification;\n\nclass Welcome extends Notification\n{\n}\n",
        ];
        $moves = [
            ['from_path' => 'app/Models/Post.php', 'to_path' => 'app/Blog/Post.php'],
            ['from_path' => 'app/Models/Comment.php', 'to_path' => 'app/Blog/Comment.php'],
            ['from_path' => 'app/Jobs/SendDigest.php', 'to_path' => 'app/Blog/Jobs/SendDigest.php'],
            ['from_path' => 'app/Notifications/Welcome.php', 'to_path' => 'app/Blog/Notifications/Welcome.php'],
        ];
        [, $plan] = MoveKit::plan(T::repo($files), $moves);
        $kinds = array_map(static fn ($w) => $w['symbol'] . ':' . $w['kind'], $plan['runtime_persistence_warnings']);
        T::eq([
            'App\\Blog\\Comment:eloquent_model',
            'App\\Blog\\Jobs\\SendDigest:queued_job',
            'App\\Blog\\Notifications\\Welcome:notification',
            'App\\Blog\\Post:eloquent_model',
            'App\\Blog\\Post:polymorphic_relation',
        ], $kinds);
        T::contains('enforceMorphMap', $plan['runtime_persistence_warnings'][0]['suggestion']);

        $files['app/Providers/AppServiceProvider.php'] = "<?php\n\nnamespace App\\Providers;\n\nuse App\\Models\\Post;\nuse Illuminate\\Database\\Eloquent\\Relations\\Relation;\n\nclass AppServiceProvider\n{\n    public function boot(): void\n    {\n        Relation::enforceMorphMap(['post' => Post::class, 'comment' => 'App\\Models\\Comment']);\n    }\n}\n";
        [, $plan] = MoveKit::plan(T::repo($files), $moves);
        $kinds = array_map(static fn ($w) => $w['symbol'] . ':' . $w['kind'], $plan['runtime_persistence_warnings']);
        T::eq(['App\\Blog\\Jobs\\SendDigest:queued_job', 'App\\Blog\\Notifications\\Welcome:notification'], $kinds);
        // The morph map itself follows the move.
        $prov = MoveKit::imports($plan, 'app/Providers/AppServiceProvider.php');
        T::true(in_array('use App\\Blog\\Post;', $prov ?? [], true), T::show($prov));
        $bodies = array_column($plan['file_rewrites'][array_search('app/Providers/AppServiceProvider.php', array_column($plan['file_rewrites'], 'path'), true)]['symbol_rewrites'], 'body');
        T::contains("'comment' => 'App\\Blog\\Comment'", implode("\n", $bodies));
    },

    'rejects unknown sources, existing targets, duplicate targets and PSR-4 class renames' => function () use ($blogFiles) {
        $root = T::repo($blogFiles());
        $snap = T::import($root);
        $err = static function (array $moves) use ($snap): string {
            try {
                Mover::plan($snap, $moves, Server::$repoRoot);
            } catch (InvalidArgumentException $e) {
                return $e->getMessage();
            }
            throw new AssertionFailed('expected a refusal for ' . T::show($moves));
        };
        T::contains('no container', $err([['from_path' => 'app/Nope.php', 'to_path' => 'app/X/Nope.php']]));
        T::contains('already exists', $err([['from_path' => 'app/Models/Post.php', 'to_path' => 'app/Models/Author.php']]));
        T::contains('moved twice', $err([['from_path' => 'app/Models/Post.php', 'to_path' => 'app/X/Post.php'], ['from_path' => 'app/Models', 'to_path' => 'app/X']]));
        $routes = T::import(T::repo(['routes/a.php' => "<?php\n\nreturn 1;\n", 'routes/b.php' => "<?php\n\nreturn 2;\n"]));
        try {
            Mover::plan($routes, [['from_path' => 'routes/a.php', 'to_path' => 'routes/c.php'], ['from_path' => 'routes/b.php', 'to_path' => 'routes/c.php']], Server::$repoRoot);
            throw new AssertionFailed('duplicate target accepted');
        } catch (InvalidArgumentException $e) {
            T::contains('two moves target', $e->getMessage());
        }
        T::contains('PSR-4', $err([['from_path' => 'app/Models/Post.php', 'to_path' => 'app/X/Article.php']]));
    },

    'nearest composer.json wins for nested apps (monorepo / SACE fixture layout)' => function () {
        $dir = T::tempDir('mono');
        @mkdir($dir . '/apps/shop', 0777, true);
        file_put_contents($dir . '/apps/shop/composer.json', json_encode(['autoload' => ['psr-4' => ['Shop\\' => 'src/']]]));
        T::eq(['Shop\\' => ['apps/shop/src']], Mover::psr4For($dir, 'apps/shop/src/Cart/Item.php'));
        T::eq([], Mover::psr4For($dir, 'tools/x.php'));
    },
];
