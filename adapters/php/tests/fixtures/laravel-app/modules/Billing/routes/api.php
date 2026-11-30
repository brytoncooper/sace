<?php

use App\Http\Controllers\HealthController;
use Illuminate\Support\Facades\Route;

Route::get('/billing/health', HealthController::class)->name('billing.health');
