<?php

declare(strict_types=1);

use Sace\PhpAdapter\Importer;
use Sace\PhpAdapter\RoutePrefixes;
use Sace\PhpAdapter\Routes;
use Sace\PhpAdapter\Server;

/**
 * Route lines `METHOD /uri [name]` of a static route extraction from `$root`.
 *
 * @return list<string>
 */
function monorepoRouteLines(string $root): array
{
    $lines = array_map(static fn ($r) => $r['method'] . ' ' . $r['uri'] . ($r['name'] !== null && $r['name'] !== '' ? ' [' . $r['name'] . ']' : ''), Server::extractRoutes(['repo_root' => $root]));
    sort($lines, SORT_STRING);
    return $lines;
}

/**
 * A monorepo: three nested Laravel apps under `apps/` (each with `bootstrap/app.php` and its own
 * `composer.json`) and a package that has `routes/api.php` but no `bootstrap/app.php`. The parent
 * has no Laravel app of its own.
 */
function monorepoLayout(): string
{
    $h = "<?php\n\nuse App\\Http\\Controllers\\ProjectController;\nuse Illuminate\\Support\\Facades\\Route;\n\n";
    $controller = "<?php\n\nnamespace App\\Http\\Controllers;\n\nclass ProjectController\n{\n    public function index() {}\n\n    public function show() {}\n}\n";
    $composer = json_encode(['require' => ['laravel/framework' => '^11.0'], 'autoload' => ['psr-4' => ['App\\' => 'app/']]], JSON_UNESCAPED_SLASHES);
    return T::repo([
        // Laravel 11 skeleton: api: file (default /api prefix) and a then: closure using base_path().
        'apps/api/composer.json' => $composer,
        'apps/api/bootstrap/app.php' => "<?php\n\nuse Illuminate\\Foundation\\Application;\nuse Illuminate\\Support\\Facades\\Route;\n\nreturn Application::configure(basePath: dirname(__DIR__))\n    ->withRouting(\n        web: __DIR__.'/../routes/web.php',\n        api: __DIR__.'/../routes/api.php',\n        then: function () {\n            Route::prefix('webhooks')->name('webhooks.')->group(base_path('routes/webhooks.php'));\n        },\n    )->create();\n",
        'apps/api/routes/api.php' => $h . "Route::get('/projects/{project}', [ProjectController::class, 'show'])->name('projects.show');\n",
        'apps/api/routes/web.php' => $h . "Route::get('/', [ProjectController::class, 'index']);\n",
        'apps/api/routes/webhooks.php' => $h . "Route::post('/stripe', [ProjectController::class, 'index'])->name('stripe');\n",
        'apps/api/app/Http/Controllers/ProjectController.php' => $controller,
        'apps/api/storage/framework/views/0a1b2c.php' => "<?php echo 'compiled view';\n",
        'apps/api/bootstrap/cache/packages.php' => "<?php return [];\n",
        // A sibling whose name starts with the first app's: custom apiPrefix, RouteServiceProvider with base_path().
        'apps/api-admin/composer.json' => $composer,
        'apps/api-admin/bootstrap/app.php' => "<?php\n\nuse Illuminate\\Foundation\\Application;\n\nreturn Application::configure(basePath: dirname(__DIR__))\n    ->withRouting(\n        api: __DIR__.'/../routes/api.php',\n        apiPrefix: 'admin/v2',\n    )->create();\n",
        'apps/api-admin/routes/api.php' => $h . "Route::get('/projects', [ProjectController::class, 'index'])->name('projects.index');\n",
        'apps/api-admin/routes/internal.php' => $h . "Route::get('/health', [ProjectController::class, 'index']);\n",
        'apps/api-admin/app/Providers/RouteServiceProvider.php' => "<?php\n\nnamespace App\\Providers;\n\nuse Illuminate\\Support\\Facades\\Route;\nuse Illuminate\\Foundation\\Support\\Providers\\RouteServiceProvider as Base;\n\nclass RouteServiceProvider extends Base\n{\n    public function boot(): void\n    {\n        \$this->routes(function () {\n            Route::middleware('api')->prefix('internal')->group(base_path('routes/internal.php'));\n        });\n    }\n}\n",
        'apps/api-admin/app/Http/Controllers/ProjectController.php' => $controller,
        // No routing rule at all: routes/api.php of the app gets the default /api prefix.
        'apps/legacy/composer.json' => $composer,
        'apps/legacy/bootstrap/app.php' => "<?php\n\n\$app = new Illuminate\\Foundation\\Application(dirname(__DIR__));\n\nreturn \$app;\n",
        'apps/legacy/routes/api.php' => $h . "Route::get('/ping', [ProjectController::class, 'index']);\n",
        'apps/legacy/app/Http/Controllers/ProjectController.php' => $controller,
        // Not an app root (no bootstrap/app.php): no default prefix, storage/ kept.
        'packages/billing/composer.json' => json_encode(['require' => ['illuminate/support' => '^11.0']]),
        'packages/billing/routes/api.php' => $h . "Route::get('/invoices', [ProjectController::class, 'index']);\n",
        'packages/billing/storage/Ledger.php' => "<?php\n\nnamespace Billing\\Storage;\n\nclass Ledger\n{\n}\n",
    ], []);
}

return [
    'monorepo parent import gives each nested app the prefixes of importing it directly' => function () {
        $root = monorepoLayout();
        $want = [
            'apps/api' => ['GET /', 'GET /api/projects/{project} [projects.show]', 'POST /webhooks/stripe [webhooks.stripe]'],
            'apps/api-admin' => ['GET /admin/v2/projects [projects.index]', 'GET /internal/health'],
            'apps/legacy' => ['GET /api/ping'],
        ];
        $union = ['GET /invoices'];
        foreach ($want as $app => $lines) {
            sort($lines, SORT_STRING);
            T::eq($lines, monorepoRouteLines($root . '/' . $app), "direct import of {$app}");
            array_push($union, ...$lines);
        }
        sort($union, SORT_STRING);
        T::eq($union, monorepoRouteLines($root), 'parent import');
        $show = array_values(array_filter(Server::extractRoutes(['repo_root' => $root]), static fn ($r) => $r['uri'] === '/api/projects/{project}'))[0];
        T::eq('sym_php_apps_api_routes_api____stmt_1', $show['symbol_id']);
        T::true($show['controller_symbol'] !== null, 'nested controller resolves: ' . json_encode($show));
    },
    'app roots: nested bootstrap/app.php dirs, longest first, always the repo root' => function () {
        T::eq(['apps/api-admin/', 'apps/api/', ''], RoutePrefixes::appRoots(['apps/api/bootstrap/app.php', 'apps/api-admin/bootstrap/app.php', 'packages/billing/routes/api.php', 'apps/api/routes/api.php']));
        T::eq([''], RoutePrefixes::appRoots(['bootstrap/app.php', 'routes/api.php', 'modules/Billing/routes/api.php']));
        T::eq('apps/api/', RoutePrefixes::appOf(['apps/api-admin/', 'apps/api/', ''], 'apps/api/routes/api.php'));
        T::eq('apps/api-admin/', RoutePrefixes::appOf(['apps/api-admin/', 'apps/api/', ''], 'apps/api-admin/routes/api.php'));
        T::eq('', RoutePrefixes::appOf(['apps/api-admin/', 'apps/api/', ''], 'packages/billing/routes/api.php'));
        T::eq('api', Routes::filePrefix('apps/api/routes/api.php', 'apps/api/'));
        T::eq('', Routes::filePrefix('apps/api/routes/api.php'));
        T::eq('', Routes::filePrefix('apps/api/routes/web.php', 'apps/api/'));
        T::eq('api', Routes::filePrefix('routes/api.php'));
    },
    'nested app storage/ and bootstrap/cache/ are not imported, other storage/ dirs are' => function () {
        $files = Importer::collectFiles(monorepoLayout());
        T::true(!in_array('apps/api/storage/framework/views/0a1b2c.php', $files, true), 'nested storage excluded: ' . json_encode($files));
        T::true(!in_array('apps/api/bootstrap/cache/packages.php', $files, true), 'nested bootstrap/cache excluded');
        T::true(in_array('packages/billing/storage/Ledger.php', $files, true), 'non-app storage kept');
        T::true(in_array('apps/api/bootstrap/app.php', $files, true), 'nested bootstrap/app.php kept');
    },
    'editing a nested bootstrap/app.php on disk relearns that app, and only that app' => function () {
        $root = (string) realpath(monorepoLayout());
        RoutePrefixes::forget($root);
        T::eq(['prefix' => 'api', 'name' => ''], RoutePrefixes::for($root, 'apps/legacy/routes/api.php'));
        T::eq(['prefix' => 'admin/v2', 'name' => ''], RoutePrefixes::for($root, 'apps/api-admin/routes/api.php'));
        T::eq(['prefix' => '', 'name' => ''], RoutePrefixes::for($root, 'packages/billing/routes/api.php'));
        // apps/legacy/bootstrap/app.php registers no rule; it is watched because it is an app root.
        file_put_contents($root . '/apps/legacy/bootstrap/app.php', "<?php\n\nuse Illuminate\\Foundation\\Application;\n\nreturn Application::configure(basePath: dirname(__DIR__))\n    ->withRouting(\n        api: __DIR__.'/../routes/api.php',\n        apiPrefix: 'legacy/v1',\n    )->create();\n");
        clearstatcache();
        T::true(RoutePrefixes::refreshIfChanged($root), 'nested bootstrap/app.php is watched');
        T::eq(['prefix' => 'legacy/v1', 'name' => ''], RoutePrefixes::for($root, 'apps/legacy/routes/api.php'));
        T::eq(['prefix' => 'admin/v2', 'name' => ''], RoutePrefixes::for($root, 'apps/api-admin/routes/api.php'));
        T::eq(['prefix' => 'api', 'name' => ''], RoutePrefixes::for($root, 'apps/api/routes/api.php'));
        RoutePrefixes::forget($root);
    },
];
