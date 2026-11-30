<?php

declare(strict_types=1);

namespace App\Services;

use App\Contracts\PublishesPosts;
use App\Enums\PostStatus;
use App\Models\{Post, User};
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;

final readonly class PostService implements PublishesPosts
{
    public function __construct(
        private SlugGenerator $slugs,
    ) {
    }

    /**
     * Create a draft post for the author.
     */
    public function createDraft(User $author, string $title, string $body): Post
    {
        return DB::transaction(function () use ($author, $title, $body) {
            $post = Post::create([
                'title' => $title,
                'body' => $body,
                'status' => PostStatus::Draft,
                'user_id' => $author->id,
                'slug' => $this->slugs->generate($title),
            ]);
            Log::info('draft created', ['post' => $post->id]);

            return $post;
        });
    }

    public function publish(Post $post, bool $notify = true): Post
    {
        $post->status = PostStatus::Published;
        $post->published_at = now();
        $post->save();

        if ($notify) {
            event('post.published', [$post]);
        }

        return $post;
    }
}
