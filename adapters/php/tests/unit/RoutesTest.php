<?php

declare(strict_types=1);

use Sace\PhpAdapter\Routes;
use Sace\PhpAdapter\Server;

/** Route table lines `METHOD /uri -> action [name]` of a routes file body. */
function routeLines(string $file, string $code): array
{
    $root = T::repo([
        'app/Http/Controllers/PostController.php' => "<?php\n\nnamespace App\\Http\\Controllers;\n\nclass PostController\n{\n    public function index() {}\n}\n",
        $file => $code,
    ]);
    $routes = Server::extractRoutes(['repo_root' => $root]);
    return array_map(static fn ($r) => $r['method'] . ' ' . $r['uri'] . ' -> ' . $r['action'] . ($r['name'] !== null ? ' [' . $r['name'] . ']' : ''), $routes);
}

const ROUTE_HEADER = "<?php\n\nuse App\\Http\\Controllers\\PostController;\nuse Illuminate\\Support\\Facades\\Route;\n\n";

return [
    'fixture api routes carry the /api prefix, apiResource except, tuples, invokables, groups' => function () {
        $routes = Server::extractRoutes(['repo_root' => T::FIXTURE]);
        $lines = array_map(static fn ($r) => $r['method'] . ' ' . $r['uri'] . ' -> ' . $r['action'], $routes);
        foreach ([
            'GET /api/user -> Closure',
            'GET /api/health -> App\\Http\\Controllers\\HealthController@__invoke',
            'GET /api/posts -> App\\Http\\Controllers\\PostController@index',
            'POST /api/posts -> App\\Http\\Controllers\\PostController@store',
            'GET /api/posts/{post} -> App\\Http\\Controllers\\PostController@show',
            'DELETE /api/posts/{post} -> App\\Http\\Controllers\\PostController@destroy',
            'POST /api/posts/{post}/publish -> App\\Http\\Controllers\\PostController@publish',
            'GET /api/v2/posts -> App\\Http\\Controllers\\PostController@index',
            'GET / -> Closure',
        ] as $want) {
            T::true(in_array($want, $lines, true), "route {$want} in " . json_encode($lines));
        }
        T::true(!in_array('PUT /api/posts/{post} -> App\\Http\\Controllers\\PostController@update', $lines, true), 'except([update])');
        $publish = array_values(array_filter($routes, static fn ($r) => $r['uri'] === '/api/posts/{post}/publish'))[0];
        T::eq('posts.publish', $publish['name']);
        T::eq('sym_php_app_Http_Controllers_PostController__PostController', $publish['controller_symbol']);
        T::eq('sym_php_routes_api____stmt_3', $publish['symbol_id']);
        $v2 = array_values(array_filter($routes, static fn ($r) => $r['uri'] === '/api/v2/posts'))[0];
        T::eq('v2.posts.index', $v2['name']);
        Server::$repoRoot = realpath(T::FIXTURE);
    },
    'routes are the contract surface of the route symbol' => function () {
        $s = T::sym(T::fixture(), '__stmt_3', 'routes/api.php')['contract']['surface'];
        T::eq(implode("\n", [
            'DELETE /api/posts/{post} -> App\\Http\\Controllers\\PostController@destroy [posts.destroy]',
            'GET /api/posts -> App\\Http\\Controllers\\PostController@index [posts.index]',
            'GET /api/posts/{post} -> App\\Http\\Controllers\\PostController@show [posts.show]',
            'POST /api/posts -> App\\Http\\Controllers\\PostController@store [posts.store]',
            'POST /api/posts/{post}/publish -> App\\Http\\Controllers\\PostController@publish [posts.publish]',
        ]), $s);
    },
    'full resource, only, parameters, nested resources' => function () {
        $l = routeLines('routes/web.php', ROUTE_HEADER . "Route::resource('photos', PostController::class)->only(['index', 'edit']);\n\nRoute::resource('categories', PostController::class)->only(['show'])->parameters(['categories' => 'cat']);\n\nRoute::apiResource('photos.comments', PostController::class)->only(['show']);\n");
        T::eq([
            'GET /categories/{cat} -> App\\Http\\Controllers\\PostController@show [categories.show]',
            'GET /photos -> App\\Http\\Controllers\\PostController@index [photos.index]',
            'GET /photos/{photo}/comments/{comment} -> App\\Http\\Controllers\\PostController@show [photos.comments.show]',
            'GET /photos/{photo}/edit -> App\\Http\\Controllers\\PostController@edit [photos.edit]',
        ], $l);
    },
    'update registers PUT and PATCH, resources() expands a map' => function () {
        $l = routeLines('routes/web.php', ROUTE_HEADER . "Route::apiResources(['tags' => PostController::class]);\n");
        T::true(in_array('PUT /tags/{tag} -> App\\Http\\Controllers\\PostController@update [tags.update]', $l, true), 'PUT');
        T::true(in_array('PATCH /tags/{tag} -> App\\Http\\Controllers\\PostController@update [tags.update]', $l, true), 'PATCH');
        T::eq(6, count($l));
    },
    'match, any, view, redirect, legacy strings and array groups' => function () {
        $l = routeLines('routes/web.php', ROUTE_HEADER
            . "Route::match(['get', 'post'], '/form', [PostController::class, 'index']);\n\n"
            . "Route::any('/any', fn () => 1);\n\n"
            . "Route::view('/welcome', 'welcome');\n\n"
            . "Route::redirect('/old', '/new');\n\n"
            . "Route::group(['prefix' => 'admin', 'as' => 'admin.', 'namespace' => 'App\\Http\\Controllers'], function () {\n    Route::get('/dash', 'PostController@index')->name('dash');\n});\n");
        foreach ([
            'GET /form -> App\\Http\\Controllers\\PostController@index',
            'POST /form -> App\\Http\\Controllers\\PostController@index',
            'ANY /any -> Closure',
            'GET /welcome -> view:welcome',
            'ANY /old -> redirect:/new',
            'GET /admin/dash -> App\\Http\\Controllers\\PostController@index [admin.dash]',
        ] as $want) {
            T::true(in_array($want, $l, true), "{$want} in " . json_encode($l));
        }
    },
    'singleton and nested prefixes' => function () {
        $l = routeLines('routes/api.php', ROUTE_HEADER . "Route::prefix('v1')->group(function () {\n    Route::prefix('/me/')->group(function () {\n        Route::singleton('profile', PostController::class);\n    });\n});\n");
        T::eq([
            'GET /api/v1/me/profile -> App\\Http\\Controllers\\PostController@show [profile.show]',
            'PATCH /api/v1/me/profile -> App\\Http\\Controllers\\PostController@update [profile.update]',
            'PUT /api/v1/me/profile -> App\\Http\\Controllers\\PostController@update [profile.update]',
            'GET /api/v1/me/profile/edit -> App\\Http\\Controllers\\PostController@edit [profile.edit]',
        ], $l);
    },
    'default prefixes and resource parameter names' => function () {
        T::eq('', Routes::filePrefix('app/Http/Kernel.php'));
        T::eq('api', Routes::filePrefix('routes/api.php'));
        T::eq('', Routes::filePrefix('routes/web.php'));
        T::eq('post', Routes::singular('posts'));
        T::eq('category', Routes::singular('categories'));
        T::eq('box', Routes::singular('boxes'));
        T::eq('person', Routes::singular('people'));
    },
    'fixture domain routes outside routes/: bootstrap then:, a ServiceProvider, a glob of modules, an in-file prefix' => function () {
        $routes = Server::extractRoutes(['repo_root' => T::FIXTURE]);
        Server::$repoRoot = realpath(T::FIXTURE);
        $by = [];
        foreach ($routes as $r) {
            $by[$r['method'] . ' ' . $r['uri']] = $r;
        }
        $assets = 'App\\Domains\\ProjectAssets\\Http\\Controllers\\ProjectAssetController';
        foreach ([
            'GET /api/project-assets' => [$assets . '@index', 'project-assets.index', 'sym_php_app_Domains_ProjectAssets_routes____stmt_1'],
            'POST /api/project-assets' => [$assets . '@store', 'project-assets.store', 'sym_php_app_Domains_ProjectAssets_routes____stmt_1'],
            'POST /api/phone-sync/devices/{device}/sync' => ['App\\Domains\\PhoneSync\\Http\\Controllers\\SyncController@__invoke', 'phone-sync.sync', 'sym_php_app_Domains_PhoneSync_routes_api____stmt_1'],
            'GET /api/billing/health' => ['App\\Http\\Controllers\\HealthController@__invoke', 'billing.health', 'sym_php_modules_Billing_routes_api____stmt_1'],
            'GET /v2/assets' => [$assets . '@index', 'assets.index', 'sym_php_app_Domains_Assets_routes____stmt_1'],
        ] as $key => [$action, $name, $sid]) {
            T::true(isset($by[$key]), "{$key} in " . json_encode(array_keys($by)));
            T::eq([$action, $name, $sid], [$by[$key]['action'], $by[$key]['name'], $by[$key]['symbol_id']], $key);
        }
        T::eq('sym_php_app_Domains_ProjectAssets_Http_Controllers_ProjectAssetController__ProjectAssetController__index', $by['GET /api/project-assets']['action_symbol']);
        T::eq('sym_php_app_Domains_ProjectAssets_Http_Controllers_ProjectAssetController__ProjectAssetController', $by['GET /api/project-assets']['controller_symbol']);
        T::eq('sym_php_app_Http_Controllers_PostController__PostController__publish', $by['POST /api/posts/{post}/publish']['action_symbol']);
        // The same contracts and edges come out of the import itself.
        $snap = T::fixture();
        T::eq(
            "GET /api/project-assets -> {$assets}@index [project-assets.index]\nPOST /api/project-assets -> {$assets}@store [project-assets.store]",
            T::sym($snap, '__stmt_1', 'app/Domains/ProjectAssets/routes.php')['contract']['surface'],
        );
        T::true(in_array('app_Domains_ProjectAssets_Http_Controllers_ProjectAssetController__ProjectAssetController__store:Calls', T::edges(T::sym($snap, '__stmt_1', 'app/Domains/ProjectAssets/routes.php')), true), 'route -> exact method');
        T::eq([], T::validate($snap, [T::sym($snap, '__stmt_1', 'app/Domains/ProjectAssets/routes.php')['symbol_id']]));
    },
    'prefix rules: withRouting arrays and apiPrefix, RouteServiceProvider, loadRoutesFrom, require, nested files, $router' => function () {
        $root = T::repo([
            'app/Http/Controllers/PostController.php' => "<?php\n\nnamespace App\\Http\\Controllers;\n\nclass PostController\n{\n    public function index() {}\n}\n",
            'bootstrap/app.php' => "<?php\n\nuse Illuminate\\Foundation\\Application;\n\nreturn Application::configure(basePath: dirname(__DIR__))\n    ->withRouting(\n        web: [__DIR__.'/../routes/web.php', __DIR__.'/../routes/admin.php'],\n        api: __DIR__.'/../routes/api.php',\n        apiPrefix: 'rest/v1',\n    )->create();\n",
            'routes/api.php' => ROUTE_HEADER . "Route::get('/posts', [PostController::class, 'index']);\n",
            'routes/admin.php' => ROUTE_HEADER . "Route::get('/admin', [PostController::class, 'index']);\n",
            'app/Providers/RouteServiceProvider.php' => "<?php\n\nnamespace App\\Providers;\n\nuse Illuminate\\Support\\Facades\\Route;\nuse Illuminate\\Foundation\\Support\\Providers\\RouteServiceProvider as Base;\n\nclass RouteServiceProvider extends Base\n{\n    public function boot(): void\n    {\n        \$this->routes(function () {\n            Route::middleware('api')->prefix('legacy')->name('legacy.')->group(base_path('app/Legacy/routes.php'));\n        });\n    }\n}\n",
            'app/Legacy/routes.php' => ROUTE_HEADER . "Route::get('/old', [PostController::class, 'index'])->name('old');\n\nRoute::prefix('nested')->group(__DIR__ . '/nested.php');\n",
            'app/Legacy/nested.php' => ROUTE_HEADER . "Route::get('/deep', [PostController::class, 'index'])->name('deep');\n",
            'modules/Shop/Providers/ShopServiceProvider.php' => "<?php\n\nnamespace Modules\\Shop\\Providers;\n\nuse Illuminate\\Support\\Facades\\Route;\nuse Illuminate\\Support\\ServiceProvider;\n\nclass ShopServiceProvider extends ServiceProvider\n{\n    public function boot(): void\n    {\n        Route::prefix('shop')->group(function () {\n            \$this->loadRoutesFrom(__DIR__ . '/../routes.php');\n            require dirname(__DIR__) . '/extra.php';\n        });\n        Route::get('/inline', [\\App\\Http\\Controllers\\PostController::class, 'index']);\n    }\n}\n",
            'modules/Shop/routes.php' => ROUTE_HEADER . "Route::get('/cart', [PostController::class, 'index']);\n",
            'modules/Shop/extra.php' => "<?php\n\n\$router->get('/extra', [\\App\\Http\\Controllers\\PostController::class, 'index']);\n",
        ]);
        $lines = array_map(static fn ($r) => $r['method'] . ' ' . $r['uri'] . ($r['name'] !== null ? ' [' . $r['name'] . ']' : '') . ' @' . $r['symbol_id'], Server::extractRoutes(['repo_root' => $root]));
        foreach ([
            'GET /rest/v1/posts @sym_php_routes_api____stmt_1',
            'GET /admin @sym_php_routes_admin____stmt_1',
            'GET /legacy/old [legacy.old] @sym_php_app_Legacy_routes____stmt_1',
            'GET /legacy/nested/deep [legacy.deep] @sym_php_app_Legacy_nested____stmt_1',
            'GET /shop/cart @sym_php_modules_Shop_routes____stmt_1',
            'GET /shop/extra @sym_php_modules_Shop_extra____stmt_1',
            'GET /inline @sym_php_modules_Shop_Providers_ShopServiceProvider__ShopServiceProvider__boot',
        ] as $want) {
            T::true(in_array($want, $lines, true), "{$want} in " . json_encode($lines));
        }
    },
    'SACE_PHP_API_PREFIX overrides the api prefix of routes/api.php and of withRouting(api:)' => function () {
        putenv('SACE_PHP_API_PREFIX=v9');
        try {
            T::eq('v9', Routes::filePrefix('routes/api.php'));
            $l = routeLines('routes/api.php', ROUTE_HEADER . "Route::get('/x', [PostController::class, 'index']);\n");
            T::eq(['GET /v9/x -> App\\Http\\Controllers\\PostController@index'], $l);
        } finally {
            putenv('SACE_PHP_API_PREFIX');
        }
    },
];
