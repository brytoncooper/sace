<?php

use App\Http\Controllers\HealthController;
use App\Http\Controllers\PostController;
use App\Http\Middleware\EnsureJson;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Route;

Route::get('/user', function (Request $request) {
    return $request->user();
})->middleware('auth:sanctum');

Route::get('/health', HealthController::class)->name('health');

Route::middleware(EnsureJson::class)->group(function () {
    Route::apiResource('posts', PostController::class)->except(['update']);
    Route::post('posts/{post}/publish', [PostController::class, 'publish'])->name('posts.publish');
});

Route::prefix('v2')->name('v2.')->controller(PostController::class)->group(function () {
    Route::get('/posts', 'index')->name('posts.index');
});
