<?php

namespace App\Domains\PhoneSync\Providers;

use Illuminate\Support\Facades\Route;
use Illuminate\Support\ServiceProvider;

class PhoneSyncServiceProvider extends ServiceProvider
{
    public function boot(): void
    {
        Route::middleware('api')
            ->prefix('api/phone-sync')
            ->name('phone-sync.')
            ->group(__DIR__.'/../routes/api.php');
    }
}
