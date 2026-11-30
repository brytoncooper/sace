<?php

namespace App\Domains\PhoneSync\Http\Controllers;

use Illuminate\Http\JsonResponse;

final class SyncController
{
    public function __invoke(string $device): JsonResponse
    {
        return response()->json(['device' => $device, 'synced' => true]);
    }
}
