<?php

declare(strict_types=1);

use Sace\PhpAdapter\Renamer;
use Sace\PhpAdapter\Server;

return [
    'class rename touches code only, never strings, comments, members or variables' => function () {
        $body = <<<'PHP'
/**
 * Uses Post in docs.
 */
class PostController extends Controller
{
    public function show(Post $post, ?\App\Models\Post $other): Post|null
    {
        // Post comment
        $x = new Post();
        $y = Post::query()->where('Post', "Post {$post->Post}")->first();
        $z = $this->Post;
        $q = Post::class;
        $posts = PostRepository::all();
        $w = <<<TXT
        Post in heredoc
        TXT;
        return $post instanceof Post ? $post : null;
    }

    public function Post(): void
    {
    }
}
PHP;
        $out = Renamer::rename($body, 'Post', 'Article');
        $expected = str_replace(
            ['show(Post $post', '?\App\Models\Post $other', '): Post|null', 'new Post()', '$y = Post::query()', '$q = Post::class', 'instanceof Post ?'],
            ['show(Article $post', '?\App\Models\Article $other', '): Article|null', 'new Article()', '$y = Article::query()', '$q = Article::class', 'instanceof Article ?'],
            $body
        );
        T::eq($expected, $out['body']);
        T::eq(7, $out['replacements']);
    },
    'definition, use lines, group use and trait use' => function () {
        T::eq(['body' => 'class Article extends Model', 'replacements' => 1], Renamer::rename('class Post extends Model', 'Post', 'Article'));
        T::eq(['body' => 'use App\Models\Article;', 'replacements' => 1], Renamer::rename('use App\Models\Post;', 'Post', 'Article'));
        T::eq(['body' => 'use App\Models\{Article, User};', 'replacements' => 1], Renamer::rename('use App\Models\{Post, User};', 'Post', 'Article'));
        T::eq(['body' => 'use App\Models\Article as P;', 'replacements' => 1], Renamer::rename('use App\Models\Post as P;', 'Post', 'Article'));
        $out = Renamer::rename("class A\n{\n    use HasSlug, Other;\n}", 'HasSlug', 'Sluggable');
        T::eq("class A\n{\n    use Sluggable, Other;\n}", $out['body']);
    },
    'function rename: definition and calls, not methods, named args or strings' => function () {
        $body = <<<'PHP'
if (! function_exists('post_url')) {
    function post_url(Post $post): string
    {
        return route('posts.show', $post);
    }
}
PHP;
        $out = Renamer::rename($body, 'post_url', 'article_url');
        T::eq(str_replace('function post_url(', 'function article_url(', $body), $out['body'], 'string in function_exists untouched');
        $caller = "class X\n{\n    public function post_url() {}\n\n    public function y()\n    {\n        return post_url(\$p) . \$this->post_url() . f(post_url: 1) . X::post_url();\n    }\n}";
        $out = Renamer::rename($caller, 'post_url', 'article_url');
        T::eq(str_replace('return post_url($p)', 'return article_url($p)', $caller), $out['body']);
        T::eq(1, $out['replacements']);
    },
    'longer identifiers, namespace segments and class constants stay' => function () {
        $body = "namespace App\\Post;\n\nclass Postal\n{\n    const Post = 1;\n\n    public function f()\n    {\n        return PostService::run(self::Post, \\App\\Post\\Thing::class);\n    }\n}";
        T::eq(['body' => $body, 'replacements' => 0], Renamer::rename($body, 'Post', 'Article'));
    },
    'enum rename with cases referenced statically' => function () {
        $out = Renamer::rename("enum PostStatus: string\n{\n    case Draft = 'draft';\n\n    public static function default(): self\n    {\n        return PostStatus::Draft;\n    }\n}", 'PostStatus', 'State');
        T::contains('enum State: string', $out['body']);
        T::contains('return State::Draft;', $out['body']);
        T::eq(2, $out['replacements']);
    },
    'bodies that include the open tag and unchanged no-op' => function () {
        T::eq(['body' => "<?php\n\nnew Article();\n", 'replacements' => 1], Renamer::rename("<?php\n\nnew Post();\n", 'Post', 'Article'));
        T::eq(['body' => 'x', 'replacements' => 0], Renamer::rename('x', 'Post', 'Article'));
        $threw = false;
        try {
            Renamer::rename('new Post();', 'Post', 'not-valid');
        } catch (InvalidArgumentException) {
            $threw = true;
        }
        T::true($threw, 'invalid identifier rejected');
    },
    'method rename: definition, typed callers, route tuples, C@m strings and controller groups; never an untyped receiver' => function () {
        $snap = T::fixture(); // learns each method body's class and the classes' property types
        Server::$repoRoot = realpath(T::FIXTURE);
        $def = T::sym($snap, 'PostService::publish');
        $out = Renamer::renameMethod($def['body'], 'PostService::publish', 'release', true);
        T::eq(1, $out['replacements']);
        T::true(str_starts_with($out['body'], '    public function release(Post $post, bool $notify = true): Post'), $out['body']);
        // `$this->posts` is a promoted PostService in PostController::__construct.
        $store = T::sym($snap, 'PostController::store');
        $out = Renamer::renameMethod($store['body'], 'PostService::publish', 'release', false);
        T::eq(1, $out['replacements']);
        T::contains('$this->posts->release($post, notify: false)', $out['body']);
        T::contains('$this->posts->createDraft(', $out['body'], 'other calls untouched');
        // An untyped receiver with the same method name is never renamed.
        $mixed = "    public function both(\$other, PostService \$svc): void\n    {\n        \$other->publish(1);\n        \$svc->publish(\$p);\n        \$fn = \$svc->publish(...);\n        \$s = 'publish';\n        // publish\n    }";
        $out = Renamer::renameMethod($mixed, 'PostService::publish', 'release', false);
        T::eq("    public function both(\$other, PostService \$svc): void\n    {\n        \$other->publish(1);\n        \$svc->release(\$p);\n        \$fn = \$svc->release(...);\n        \$s = 'publish';\n        // publish\n    }", $out['body']);
        // Routes: tuples, 'C@m' strings and Route::controller() groups; the static form too.
        $routes = "Route::post('posts/{post}/publish', [PostController::class, 'publish'])->name('posts.publish');\nRoute::get('/legacy', 'PostController@publish');\nRoute::controller(PostController::class)->group(function () {\n    Route::post('/p', 'publish');\n});\nRoute::get('/other', [OtherController::class, 'publish']);\nPostController::publish();";
        $out = Renamer::renameMethod($routes, 'PostController::publish', 'release', false);
        T::eq(4, $out['replacements']);
        T::eq("Route::post('posts/{post}/publish', [PostController::class, 'release'])->name('posts.publish');\nRoute::get('/legacy', 'PostController@release');\nRoute::controller(PostController::class)->group(function () {\n    Route::post('/p', 'release');\n});\nRoute::get('/other', [OtherController::class, 'publish']);\nPostController::release();", $out['body']);
        // Recursion inside the definition: `$this->m()` and `self::m()`.
        $rec = "    public function walk(int \$n): int\n    {\n        return \$n > 0 ? \$this->walk(\$n - 1) + self::walk(0) : 0;\n    }";
        T::eq(str_replace(['function walk', '$this->walk', 'self::walk'], ['function step', '$this->step', 'self::step'], $rec), Renamer::renameMethod($rec, 'Tree::walk', 'step', true)['body']);
    },
    'class rename inside a method body never renames the method declaration of the same name' => function () {
        $body = "    public function Post(): Post\n    {\n        return new Post();\n    }";
        T::eq("    public function Post(): Article\n    {\n        return new Article();\n    }", Renamer::rename($body, 'Post', 'Article')['body']);
    },
    'rename_symbol on a method end to end in-process: the renamed definition and caller validate together' => function () {
        $snap = T::fixture();
        Server::$repoRoot = realpath(T::FIXTURE);
        $def = T::sym($snap, 'PostService::createDraft');
        $caller = T::sym($snap, 'PostController::store');
        $snap = T::withBody($snap, $def['symbol_id'], Renamer::renameMethod($def['body'], 'PostService::createDraft', 'draft', true)['body']);
        $snap['symbols'][$def['symbol_id']]['display_name'] = 'draft'; // the engine renames the metadata
        $snap['symbols'][$def['symbol_id']]['contract'] = Server::analyzeSymbol($snap, $def['symbol_id'])['contract'];
        $snap = T::withBody($snap, $caller['symbol_id'], Renamer::renameMethod($caller['body'], 'PostService::createDraft', 'draft', false)['body']);
        T::eq([], T::validate($snap, [$def['symbol_id'], $caller['symbol_id']]));
        $refs = Server::analyzeSymbol($snap, $caller['symbol_id'])['refs'];
        T::true(in_array(['to' => $def['symbol_id'], 'kind' => 'Calls'], $refs, true), 'the caller still points at the same method symbol');
        // Without the caller update the stale call is caught.
        $stale = T::withBody($snap, $caller['symbol_id'], $caller['body']);
        T::contains('call to undefined method App\\Services\\PostService::createDraft()', T::messages(T::validate($stale, [$caller['symbol_id']])));
    },
    'rename_symbol_body: a bare or stale method name takes the class from the definition body' => function () {
        $snap = T::fixture();
        Server::$repoRoot = realpath(T::FIXTURE);
        $gen = T::sym($snap, 'SlugGenerator::generate');
        $draft = T::sym($snap, 'PostService::createDraft');
        // Bare display name (after a create or an earlier rename): definition first, then callers.
        $def = Renamer::renameSymbolBody($gen['body'], 'generate', 'make', true);
        T::eq(1, $def['replacements']);
        $caller = Renamer::renameSymbolBody($draft['body'], 'generate', 'make', false);
        T::eq(1, $caller['replacements'], 'a call through $this->slugs inside a DB::transaction closure');
        T::contains("'slug' => \$this->slugs->make(\$title),", $caller['body']);
        // A stale `Old::` prefix (the class was renamed since the import) is ignored for the same reason.
        T::eq(1, Renamer::renameSymbolBody($gen['body'], 'Gone::generate', 'make', true)['replacements']);
        T::eq(1, Renamer::renameSymbolBody($draft['body'], 'Gone::generate', 'make', false)['replacements']);
        // A class rename is still a token rename.
        T::eq(1, Renamer::renameSymbolBody(T::sym($snap, 'SlugGenerator')['body'], 'SlugGenerator', 'Slugger', true)['replacements']);
    },
];
