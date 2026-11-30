<?php

declare(strict_types=1);

use Sace\PhpAdapter\Analyzer;
use Sace\PhpAdapter\CodeWalker;
use Sace\PhpAdapter\Parsing;
use Sace\PhpAdapter\Server;

/** `ability` facts of one parsed source, as `ability@Model` strings. */
function abilityFacts(string $src): array
{
    $parsed = Parsing::parseResolved($src);
    $out = [];
    foreach (CodeWalker::run($parsed['stmts'], static fn (string $fqcn) => null)->facts as $f) {
        if ($f['type'] === 'ability') {
            $out[] = $f['ability'] . '@' . $f['model'];
        }
    }
    return $out;
}

/** A Laravel-style repo with policies (conventional and domain-local) and every authorization style. */
function policyRepo(): array
{
    $root = T::repo([
        'app/Models/User.php' => "<?php\n\nnamespace App\\Models;\n\nclass User extends \\Illuminate\\Foundation\\Auth\\User\n{\n}\n",
        'app/Models/ProjectAsset.php' => "<?php\n\nnamespace App\\Models;\n\nclass ProjectAsset\n{\n}\n",
        'app/Policies/ProjectAssetPolicy.php' => "<?php\n\nnamespace App\\Policies;\n\nuse App\\Models\\ProjectAsset;\nuse App\\Models\\User;\n\nclass ProjectAssetPolicy\n{\n    public function viewAny(User \$user): bool\n    {\n        return true;\n    }\n\n    public function update(User \$user, ProjectAsset \$asset): bool\n    {\n        return true;\n    }\n\n    public function viewArchived(User \$user): bool\n    {\n        return false;\n    }\n}\n",
        'app/Domains/Billing/Models/Invoice.php' => "<?php\n\nnamespace App\\Domains\\Billing\\Models;\n\nclass Invoice\n{\n}\n",
        'app/Domains/Billing/Policies/InvoicePolicy.php' => "<?php\n\nnamespace App\\Domains\\Billing\\Policies;\n\nclass InvoicePolicy\n{\n    public function view(): bool\n    {\n        return true;\n    }\n}\n",
        'app/Http/Controllers/Controller.php' => "<?php\n\nnamespace App\\Http\\Controllers;\n\nuse Illuminate\\Foundation\\Auth\\Access\\AuthorizesRequests;\n\nabstract class Controller\n{\n    use AuthorizesRequests;\n}\n",
        'app/Http/Controllers/AssetController.php' => "<?php\n\nnamespace App\\Http\\Controllers;\n\nuse App\\Domains\\Billing\\Models\\Invoice;\nuse App\\Models\\ProjectAsset;\nuse App\\Models\\User;\nuse Illuminate\\Support\\Facades\\Gate;\n\nclass AssetController extends Controller\n{\n    public function index(): void\n    {\n        \$this->authorize('viewAny', ProjectAsset::class);\n    }\n\n    public function update(ProjectAsset \$asset): void\n    {\n        \$this->authorize('update', \$asset);\n    }\n\n    public function gate(ProjectAsset \$asset): void\n    {\n        Gate::authorize('viewAny', ProjectAsset::class);\n        Gate::allows('update', \$asset);\n        Gate::denies('view-archived', ProjectAsset::class);\n    }\n\n    public function user(User \$user): void\n    {\n        \$user->can('viewAny', ProjectAsset::class);\n        \$user->cannot('update', ProjectAsset::class);\n    }\n\n    public function invoice(Invoice \$invoice): void\n    {\n        \$this->authorize('view', \$invoice);\n    }\n\n    public function noPolicy(User \$user): void\n    {\n        \$this->authorize('missing', ProjectAsset::class);\n        \$user->can('view', User::class);\n    }\n}\n",
        'routes/web.php' => "<?php\n\nuse App\\Http\\Controllers\\AssetController;\nuse App\\Models\\ProjectAsset;\nuse Illuminate\\Support\\Facades\\Route;\n\nRoute::get('/assets', [AssetController::class, 'index'])->can('viewAny', ProjectAsset::class);\n",
    ]);
    return T::import($root);
}

/** Policies registered explicitly (`$policies`, `Gate::policy`), one shadowing the naming convention. */
function registeredPolicyRepo(): string
{
    return T::repo([
        'app/Models/ProjectAsset.php' => "<?php\n\nnamespace App\\Models;\n\nclass ProjectAsset\n{\n}\n",
        'app/Models/Invoice.php' => "<?php\n\nnamespace App\\Models;\n\nclass Invoice\n{\n}\n",
        'app/Policies/ProjectAssetPolicy.php' => "<?php\n\nnamespace App\\Policies;\n\nclass ProjectAssetPolicy\n{\n    public function viewAny(): bool\n    {\n        return true;\n    }\n}\n",
        'app/Auth/AssetRules.php' => "<?php\n\nnamespace App\\Auth;\n\nclass AssetRules\n{\n    public function viewAny(): bool\n    {\n        return true;\n    }\n}\n",
        'app/Billing/InvoiceRules.php' => "<?php\n\nnamespace App\\Billing;\n\nclass InvoiceRules\n{\n    public function view(): bool\n    {\n        return true;\n    }\n}\n",
        'app/Providers/AuthServiceProvider.php' => "<?php\n\nnamespace App\\Providers;\n\nuse App\\Auth\\AssetRules;\nuse App\\Models\\ProjectAsset;\n\nclass AuthServiceProvider\n{\n    protected \$policies = [\n        ProjectAsset::class => AssetRules::class,\n    ];\n}\n",
        'app/Providers/AppServiceProvider.php' => "<?php\n\nnamespace App\\Providers;\n\nuse App\\Models\\Invoice;\nuse Illuminate\\Support\\Facades\\Gate;\n\nclass AppServiceProvider\n{\n    public function boot(): void\n    {\n        Gate::policy(Invoice::class, 'App\\Billing\\InvoiceRules');\n    }\n}\n",
        'app/Http/Controllers/AssetController.php' => "<?php\n\nnamespace App\\Http\\Controllers;\n\nuse App\\Models\\Invoice;\nuse App\\Models\\ProjectAsset;\nuse Illuminate\\Support\\Facades\\Gate;\n\nclass AssetController\n{\n    public function index(): void\n    {\n        Gate::authorize('viewAny', ProjectAsset::class);\n    }\n\n    public function invoice(Invoice \$invoice): void\n    {\n        Gate::authorize('view', \$invoice);\n    }\n}\n",
    ]);
}

return [
    'unit: authorization calls record ability facts with the static model class' => function () {
        $src = <<<'PHP'
<?php
namespace App\Http\Controllers;

use App\Models\Post;
use App\Models\User;
use Illuminate\Support\Facades\Gate;
use Illuminate\Support\Facades\Route;

function f(User $user, Post $post, $untyped) {
    $this->authorize('viewAny', Post::class);
    $this->authorize('update', $post);
    $this->authorizeForUser($user, 'delete', $post);
    Gate::authorize('viewAny', Post::class);
    Gate::allows('update', [$post, 1]);
    Gate::denies('delete', 'App\Models\Post');
    Gate::forUser($user)->check('view', $post);
    \Gate::inspect('restore', $post);
    $user->can('viewAny', Post::class);
    $user->cannot('update', $post);
    Route::get('/posts', fn () => 1)->can('view-any', Post::class);
    $user->can('update', $untyped);
    $user->can($untyped, Post::class);
    Gate::allows('publish-everything');
    Gate::define('update', fn () => true);
    $user->can(...$untyped);
}
PHP;
        T::eq([
            'viewAny@App\Models\Post', 'update@App\Models\Post', 'delete@App\Models\Post', 'viewAny@App\Models\Post',
            'update@App\Models\Post', 'delete@App\Models\Post', 'view@App\Models\Post', 'restore@App\Models\Post',
            'viewAny@App\Models\Post', 'update@App\Models\Post', 'view-any@App\Models\Post',
        ], abilityFacts($src));
    },
    'unit: policy guesses follow Laravel (model namespace upwards, Models => Policies swaps)' => function () {
        T::eq(['App\\Models\\Policies\\PostPolicy', 'App\\Policies\\PostPolicy'], Analyzer::policyCandidates('App\\Models\\Post'));
        T::eq([
            'App\\Domains\\ProjectAssets\\Models\\Policies\\ProjectAssetPolicy', 'App\\Domains\\ProjectAssets\\Policies\\ProjectAssetPolicy',
            'App\\Domains\\Policies\\ProjectAssetPolicy', 'App\\Policies\\ProjectAssetPolicy',
        ], Analyzer::policyCandidates('App\\Domains\\ProjectAssets\\Models\\ProjectAsset'));
        T::eq('App\\Models\\Policies\\Billing\\InvoicePolicy', Analyzer::policyCandidates('App\\Models\\Billing\\Invoice')[0]);
    },
    'integration: callers of policy methods include controller authorize, Gate, $user->can and route ->can' => function () {
        $snap = policyRepo();
        $callers = static fn (string $name) => Server::impacted($snap, T::sym($snap, $name)['symbol_id']);
        $id = static fn (string $name) => T::sym($snap, $name)['symbol_id'];
        $route = null;
        foreach ($snap['symbols'] as $sid => $sv) {
            if ($snap['containers'][$sv['container_id']]['path_meta'] === 'routes/web.php' && str_contains($sv['body'], '->can(')) {
                $route = $sid;
            }
        }
        T::true($route !== null, 'route statement found');
        $viewAny = $callers('ProjectAssetPolicy::viewAny');
        foreach ([$id('AssetController::index'), $id('AssetController::gate'), $id('AssetController::user'), $route] as $want) {
            T::true(in_array($want, $viewAny, true), "caller of ProjectAssetPolicy::viewAny: {$want} in " . T::show($viewAny));
        }
        $update = $callers('ProjectAssetPolicy::update');
        foreach ([$id('AssetController::update'), $id('AssetController::gate'), $id('AssetController::user')] as $want) {
            T::true(in_array($want, $update, true), "caller of ProjectAssetPolicy::update: {$want} in " . T::show($update));
        }
        T::eq([$id('AssetController::gate')], $callers('ProjectAssetPolicy::viewArchived'), "'view-archived' runs viewArchived");
        T::eq([$id('AssetController::invoice')], $callers('InvoicePolicy::view'), 'domain policy next to the domain model');
        T::true(in_array('app_Policies_ProjectAssetPolicy__ProjectAssetPolicy:References', T::edges(T::sym($snap, 'AssetController::index')), true), 'policy class is referenced');
        $none = T::edges(T::sym($snap, 'AssetController::noPolicy'));
        T::eq([], array_values(array_filter($none, static fn ($e) => str_contains($e, 'Policy'))), 'unknown ability / model without a policy: no policy edge: ' . T::show($none));
        T::eq([], T::validate($snap, array_keys($snap['symbols'])), 'authorization calls are never diagnosed');
    },
    'integration: registered policies ($policies, Gate::policy) win over the naming convention, also in a slice' => function () {
        $root = registeredPolicyRepo();
        $snap = T::import($root);
        $id = static fn (string $name) => T::sym($snap, $name)['symbol_id'];
        T::eq([$id('AssetController::index')], Server::impacted($snap, $id('AssetRules::viewAny')), '$policies registration');
        T::eq([], Server::impacted($snap, $id('ProjectAssetPolicy::viewAny')), 'the guessed policy is shadowed');
        T::eq([$id('AssetController::invoice')], Server::impacted($snap, $id('InvoiceRules::view')), 'Gate::policy registration in boot()');
        // A slice without the providers (what SACE hands the adapter on an edit) keeps the edge.
        $slice = $snap;
        foreach ($snap['symbols'] as $sid => $sv) {
            if (str_starts_with($snap['containers'][$sv['container_id']]['path_meta'], 'app/Providers/')) {
                unset($slice['symbols'][$sid], $slice['containers'][$sv['container_id']]);
            }
        }
        $refs = Server::analyzeSymbol($slice, $id('AssetController::index'))['refs'];
        T::true(in_array(['to' => $id('AssetRules::viewAny'), 'kind' => 'Calls'], $refs, true), 'learned registration: ' . T::show($refs));
        T::eq([], T::validate($snap, array_keys($snap['symbols'])));
    },
];
