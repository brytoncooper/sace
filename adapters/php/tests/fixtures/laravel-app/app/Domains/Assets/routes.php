<?php

use App\Domains\ProjectAssets\Http\Controllers\ProjectAssetController;
use Illuminate\Support\Facades\Route;

Route::prefix('v2/assets')->name('assets.')->group(function () {
    Route::get('/', [ProjectAssetController::class, 'index'])->name('index');
});
