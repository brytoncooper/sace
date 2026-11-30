<?php

namespace App\Http\Controllers;

use App\Http\Requests\StorePostRequest;
use App\Models\Post;
use App\Services\PostService;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Gate;

class PostController extends Controller
{
    public function __construct(private readonly PostService $posts)
    {
    }

    public function index(Request $request): JsonResponse
    {
        $posts = Post::query()
            ->published()
            ->latest()
            ->paginate($request->integer('per_page', 15));

        return response()->json($posts);
    }

    public function store(StorePostRequest $request): JsonResponse
    {
        $post = $this->posts->createDraft($request->user(), $request->validated('title'), $request->validated('body'));
        if ($request->boolean('publish')) {
            $post = $this->posts->publish($post, notify: false);
        }

        return response()->json($post, 201);
    }

    public function show(Post $post): JsonResponse
    {
        return response()->json($post->load('author'));
    }

    public function publish(Post $post): JsonResponse
    {
        Gate::authorize('update', $post);

        return response()->json($this->posts->publish($post));
    }

    public function destroy(Post $post): JsonResponse
    {
        $post->delete();

        return response()->json(null, 204);
    }
}
