<?php

namespace App\Domains\ProjectAssets\Http\Controllers;

use App\Domains\ProjectAssets\Actions\ListProjectAssets;
use App\Http\Controllers\Controller;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;

class ProjectAssetController extends Controller
{
    public function index(Request $request, ListProjectAssets $list): JsonResponse
    {
        return response()->json($list->handle($request->integer('project_id')));
    }

    public function store(Request $request): JsonResponse
    {
        return response()->json(['stored' => $request->string('name')], 201);
    }
}
