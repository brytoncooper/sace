<?php

declare(strict_types=1);

use Sace\PhpAdapter\Server;

/** The fixture plus a file of heavy Laravel magic, imported from a temp copy. */
function magicRepo(): array
{
    static $cache = null;
    if ($cache !== null) {
        Server::$repoRoot = $cache[0];
        return $cache;
    }
    $dir = T::tempDir('magic');
    T::copyTree(T::FIXTURE, $dir);
    $files = [
        'app/Http/Resources/PostResource.php' => <<<'PHP'
<?php

namespace App\Http\Resources;

use Illuminate\Http\Resources\Json\JsonResource;

class PostResource extends JsonResource
{
    public function toArray($request): array
    {
        return ['id' => $this->id, 'title' => $this->title, 'author' => $this->whenLoaded('author')];
    }
}
PHP,
        'app/Support/Fluent.php' => <<<'PHP'
<?php

namespace App\Support;

/**
 * @method static self make(array $attributes)
 */
class Fluent
{
    public function __call(string $name, array $args): mixed
    {
        return $this;
    }

    public static function __callStatic(string $name, array $args): mixed
    {
        return new static();
    }
}
PHP,
        'app/Support/Documented.php' => <<<'PHP'
<?php

namespace App\Support;

/**
 * @mixin \Illuminate\Support\Collection
 */
class Documented
{
}
PHP,
        'app/Contracts/Repository.php' => <<<'PHP'
<?php

namespace App\Contracts;

interface Repository
{
    public function find(int $id): ?object;
}
PHP,
        'app/Http/Controllers/MagicController.php' => <<<'PHP'
<?php

namespace App\Http\Controllers;

use App\Contracts\Repository;
use App\Enums\PostStatus;
use App\Http\Resources\PostResource;
use App\Models\Post;
use App\Models\User;
use App\Services\PostService;
use App\Support\Documented;
use App\Support\Fluent;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

class MagicController extends Controller
{
    public function __construct(private PostService $posts, private Repository $repo)
    {
    }

    public function index(Request $request)
    {
        $posts = Post::where('status', PostStatus::Published)->with('author')->latest()->get();
        $first = Post::query()->published()->firstOrFail();
        $first->title = Str::title($first->title);
        $first->author->posts()->count();
        $user = User::find($request->input('user_id')) ?? auth()->user();
        $count = Cache::remember('count', 60, fn () => DB::table('posts')->count());
        $status = PostStatus::from('draft');
        $maybe = PostStatus::tryFrom($request->string('status'));
        $all = PostStatus::cases();
        $label = $status->label();
        $fluent = Fluent::anything(1, 2)->chain()->more();
        $doc = (new Documented())->map(fn ($x) => $x);
        $found = $this->repo->find(1);
        $alsoFound = $this->repo->findOrFail(1);
        if (method_exists($this->posts, 'archive')) {
            $this->posts->archive($first);
        }
        $callable = $this->posts->publish(...);
        $args = [$first, false];
        $this->posts->publish(...$args);
        $this->posts->publish(post: $first, notify: false);
        $request->validate(['title' => 'required']);
        session()->flash('ok', true);
        logger()->info('index', compact('count', 'label'));
        app(PostService::class);
        app()->bind('missing', \App\Ghosts\NotInstalled::class);
        $class = \App\Services\Ghost::class;
        if ($first instanceof \App\Models\GhostModel) {
            abort(404);
        }
        collect($posts)->map->title;
        return PostResource::collection($posts)->additional(['user' => $user?->name, 'all' => $all, 'maybe' => $maybe, 'doc' => $doc, 'found' => $found, 'alsoFound' => $alsoFound, 'fluent' => $fluent, 'class' => $class, 'callable' => $callable]);
    }
}
PHP,
        'app/Providers/MacroServiceProvider.php' => <<<'PHP'
<?php

namespace App\Providers;

use Illuminate\Support\Collection;
use Illuminate\Support\ServiceProvider;

class MacroServiceProvider extends ServiceProvider
{
    public function boot(): void
    {
        Collection::macro('toUpper', function () {
            return $this->map(fn ($v) => strtoupper($v));
        });
    }
}
PHP,
        'app/Concerns/Publishable.php' => <<<'PHP'
<?php

namespace App\Concerns;

trait Publishable
{
    public static function bootPublishable(): void
    {
        static::creating(fn ($m) => $m->published = static::DEFAULT_STATE);
        self::hostHelper();
    }

    public function publishNow(): void
    {
        $this->forceFill(['published' => true])->save();
    }
}
PHP,
    ];
    foreach ($files as $rel => $code) {
        @mkdir(dirname($dir . '/' . $rel), 0777, true);
        file_put_contents($dir . '/' . $rel, $code . "\n");
    }
    $snap = T::import($dir);
    return $cache = [Server::$repoRoot, $snap];
}

return [
    'zero diagnostics on every fixture symbol' => function () {
        $snap = T::fixture();
        Server::$repoRoot = realpath(T::FIXTURE);
        $d = T::validate($snap, array_keys($snap['symbols']));
        T::eq('', T::messages($d));
    },
    'zero false positives on eloquent, facades, helpers, macros, magic and guarded calls' => function () {
        [, $snap] = magicRepo();
        $d = T::validate($snap, array_keys($snap['symbols']));
        T::eq('', T::messages($d));
    },
    'syntax error is mapped to the symbol and the line inside its body' => function () {
        [, $snap] = magicRepo();
        $sv = T::sym($snap, 'PostController::destroy');
        $body = T::swap($sv['body'], '$post->delete();', '$post->delete(;');
        $d = T::stage($snap, $sv['symbol_id'], $body);
        T::eq(1, count($d), T::messages($d));
        T::eq($sv['symbol_id'], $d[0]['symbol_id']);
        $line = substr_count(substr($body, 0, strpos($body, '$post->delete(;')), "\n") + 1;
        T::eq($line, $d[0]['line']);
        T::contains('syntax error', $d[0]['message']);
    },
    'undefined project class (App\\Services\\GhostService) is rejected with a suggestion' => function () {
        [, $snap] = magicRepo();
        $sv = T::sym($snap, 'PostController::destroy');
        $body = T::swap($sv['body'], '$post->delete();', "\\App\\Services\\GhostService::purge(\$post);\n        \$post->delete();");
        $d = T::stage($snap, $sv['symbol_id'], $body);
        T::eq(1, count($d), T::messages($d));
        T::contains('undefined class App\\Services\\GhostService', $d[0]['message']);
        T::contains('app/Services/GhostService.php does not exist', $d[0]['message']);
        T::contains('App\\Services\\PostService', (string) $d[0]['suggestion']);
    },
    'unimported short name in the controller namespace is undefined' => function () {
        [, $snap] = magicRepo();
        $sv = T::sym($snap, 'HealthController::__invoke');
        $body = T::swap($sv['body'], "return ['status'", "SlugGenerator::make();\n        return ['status'");
        $d = T::stage($snap, $sv['symbol_id'], $body);
        T::contains('undefined class App\\Http\\Controllers\\SlugGenerator', T::messages($d));
    },
    'wrong arity on PostService::publish through typed DI' => function () {
        [, $snap] = magicRepo();
        $sv = T::sym($snap, 'PostController::publish');
        $d = T::stage($snap, $sv['symbol_id'], T::swap($sv['body'], '$this->posts->publish($post)', '$this->posts->publish()'));
        T::eq(1, count($d), T::messages($d));
        T::contains('too few arguments to App\\Services\\PostService::publish(): 0 passed, 1 required (missing $post)', $d[0]['message']);
        $d = T::stage($snap, $sv['symbol_id'], T::swap($sv['body'], '$this->posts->publish($post)', '$this->posts->publish($post, true, 3)'));
        T::contains('too many arguments', T::messages($d));
        $d = T::stage($snap, $sv['symbol_id'], T::swap($sv['body'], '$this->posts->publish($post)', '$this->posts->publish($post, silent: true)'));
        T::contains('unknown named argument $silent', T::messages($d));
    },
    'missing method on a known service and a typo on an enum case' => function () {
        [, $snap] = magicRepo();
        $sv = T::sym($snap, 'PostController::publish');
        $d = T::stage($snap, $sv['symbol_id'], T::swap($sv['body'], '$this->posts->publish($post)', '$this->posts->publishNow($post)'));
        T::contains('call to undefined method App\\Services\\PostService::publishNow()', T::messages($d));
        T::eq('did you mean publish()?', $d[0]['suggestion']);
        $svc = T::sym($snap, 'PostService::publish');
        $d = T::stage($snap, $svc['symbol_id'], T::swap($svc['body'], 'PostStatus::Published;', 'PostStatus::Publishd;'));
        T::contains('undefined enum case or constant App\\Enums\\PostStatus::Publishd', T::messages($d));
        T::contains('PostStatus::Published', (string) $d[0]['suggestion']);
    },
    'static call, constructor and function arity' => function () {
        [, $snap] = magicRepo();
        $svc = T::sym($snap, 'PostService::createDraft');
        $d = T::stage($snap, $svc['symbol_id'], T::swap($svc['body'], "'slug' => \$this->slugs->generate(\$title),", "'slug' => (new SlugGenerator())->generate(),"));
        T::contains('too few arguments to App\\Services\\SlugGenerator::generate()', T::messages($d));
        $svc = T::sym($snap, 'PostService::publish');
        $d = T::stage($snap, $svc['symbol_id'], T::swap($svc['body'], "\$post->save();", "\$post->save();\n        new PostService();"));
        T::contains('too few arguments to new App\\Services\\PostService(): 0 passed, 1 required (missing $slugs)', T::messages($d));
        $obs = T::sym($snap, 'PostObserver::created');
        $d = T::stage($snap, $obs['symbol_id'], T::swap($obs['body'], "logger()", "post_url();\n        logger()"));
        T::contains('too few arguments to post_url(): 0 passed, 1 required', T::messages($d));
        $d = T::stage($snap, $obs['symbol_id'], T::swap($obs['body'], "logger()", "\\App\\Support\\missing_helper();\n        logger()"));
        T::contains('call to undefined function App\\Support\\missing_helper()', T::messages($d));
    },
    'cannot instantiate an interface, enum or abstract class' => function () {
        [, $snap] = magicRepo();
        $obs = T::sym($snap, 'PostObserver::created');
        $d = T::stage($snap, $obs['symbol_id'], T::swap($obs['body'], "logger()", "new \\App\\Contracts\\PublishesPosts();\n        new \\App\\Http\\Controllers\\Controller();\n        logger()"));
        T::contains('cannot instantiate interface App\\Contracts\\PublishesPosts', T::messages($d));
        T::contains('cannot instantiate abstract class App\\Http\\Controllers\\Controller', T::messages($d));
    },
    'signature change re-validates callers: the stale caller is rejected' => function () {
        [, $snap] = magicRepo();
        $svc = T::sym($snap, 'PostService::publish');
        $ctl = T::sym($snap, 'PostController::publish');
        $body = T::swap($svc['body'], 'public function publish(Post $post, bool $notify = true): Post', 'public function publish(Post $post, User $by, bool $notify = true): Post');
        $d = T::stage($snap, $svc['symbol_id'], $body, [$svc['symbol_id'], $ctl['symbol_id']]);
        T::eq(1, count($d), T::messages($d));
        T::eq($ctl['symbol_id'], $d[0]['symbol_id']);
        T::contains('missing $by', $d[0]['message']);
        $impacted = Server::impacted($snap, $svc['symbol_id']);
        T::true(in_array($ctl['symbol_id'], $impacted, true), 'PostController::publish is impacted by PostService::publish');
    },
    'duplicate declarations in a container and across files' => function () {
        [, $snap] = magicRepo();
        $svc = T::sym($snap, 'SlugGenerator');
        $gen = T::sym($snap, 'SlugGenerator::generate');
        $snap2 = $snap;
        $copy = $svc;
        $copy['symbol_id'] = 'sym_dup';
        $copy['order_rank'] = 99;
        $snap2['symbols']['sym_dup'] = $copy;
        $d = T::validate($snap2, ['sym_dup']);
        T::contains('duplicate declaration of class App\\Services\\SlugGenerator', T::messages($d));
        // php -l catches compile-time duplicates inside a class body too.
        $d = T::stage($snap, $gen['symbol_id'], T::swap($gen['body'], "    public function generate(", "    public function x() {}\n\n    public function x() {}\n\n    public function generate("));
        T::contains('php -l: fatal error: Cannot redeclare', T::messages($d));
    },
    'body must keep declaring the symbol name; stale contracts are caught' => function () {
        [, $snap] = magicRepo();
        $svc = T::sym($snap, 'SlugGenerator');
        $d = T::stage($snap, $svc['symbol_id'], str_replace('class SlugGenerator', 'class Slugger', $svc['body']));
        T::contains('must declare `SlugGenerator`', T::messages($d));
        $snap2 = $snap;
        $snap2['symbols'][$svc['symbol_id']]['contract'] = Sace\PhpAdapter\Model::contract('class SlugGenerator {}');
        $d = T::validate($snap2, [$svc['symbol_id']]);
        T::contains('stale contract', T::messages($d));
        T::contains('set contract_surface to: class SlugGenerator', (string) $d[0]['suggestion']);
    },
    'route action pointing at a missing controller method or class' => function () {
        [, $snap] = magicRepo();
        $r = T::sym($snap, '__stmt_3', 'routes/api.php');
        $d = T::stage($snap, $r['symbol_id'], T::swap($r['body'], "[PostController::class, 'publish']", "[PostController::class, 'publsh']"));
        T::contains('route POST /api/posts/{post}/publish points at App\\Http\\Controllers\\PostController@publsh, which does not exist', T::messages($d));
        T::eq('did you mean publish()?', $d[0]['suggestion']);
        $d = T::stage($snap, $r['symbol_id'], T::swap($r['body'], "[PostController::class, 'publish']", "[\\App\\Http\\Controllers\\GhostController::class, 'publish']"));
        T::contains('undefined class App\\Http\\Controllers\\GhostController', T::messages($d));
    },
    'migration and config edits validate; a broken migration is rejected' => function () {
        [, $snap] = magicRepo();
        $m = T::sym($snap, '__return', 'create_posts_table.php');
        T::eq([], T::stage($snap, $m['symbol_id'], T::swap($m['body'], "\$table->text('body');", "\$table->text('body');\n            \$table->json('meta')->nullable();")));
        $d = T::stage($snap, $m['symbol_id'], T::swap($m['body'], "};", "}"));
        T::contains('syntax error', T::messages($d));
        $c = T::sym($snap, '__return', 'config/app.php');
        T::eq([], T::stage($snap, $c['symbol_id'], T::swap($c['body'], "'timezone' => 'UTC',", "'timezone' => env('APP_TIMEZONE', 'UTC'),")));
    },
    'validation only reports checked symbols and ignores other languages' => function () {
        [, $snap] = magicRepo();
        $sv = T::sym($snap, 'PostController::publish');
        $snap = T::withBody($snap, $sv['symbol_id'], T::swap($sv['body'], '$this->posts->publish($post)', '$this->posts->publish()'));
        T::eq([], T::validate($snap, [T::sym($snap, 'PostService::publish')['symbol_id'], 'sym_unknown']));
        $snap['symbols']['sym_ts'] = ['symbol_id' => 'sym_ts', 'alive' => true, 'language' => 'typescript', 'container_id' => 'x', 'kind' => 'function', 'body' => 'nope('];
        T::eq([], T::validate($snap, ['sym_ts']));
    },
];
