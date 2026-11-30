<?php

namespace App\Http\Controllers;

class HealthController
{
    public function __invoke(): array
    {
        return ['status' => 'ok', 'time' => now()->toIso8601String()];
    }
}
