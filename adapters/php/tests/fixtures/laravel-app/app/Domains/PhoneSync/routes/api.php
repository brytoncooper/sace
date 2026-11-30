<?php

use App\Domains\PhoneSync\Http\Controllers\SyncController;
use Illuminate\Support\Facades\Route;

Route::post('/devices/{device}/sync', SyncController::class)->name('sync');
