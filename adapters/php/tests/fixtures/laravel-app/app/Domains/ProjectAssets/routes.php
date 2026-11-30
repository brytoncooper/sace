<?php

use App\Domains\ProjectAssets\Http\Controllers\ProjectAssetController;
use Illuminate\Support\Facades\Route;

Route::get('/', [ProjectAssetController::class, 'index'])->name('index');
Route::post('/', [ProjectAssetController::class, 'store'])->name('store');
