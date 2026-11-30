<?php

namespace App\Actions;

use App\Models\Post;
use App\Services\PostService;

final class PublishPost
{
    public function __construct(private readonly PostService $posts)
    {
    }

    /**
     * Publish a draft and notify followers.
     */
    public function handle(Post $post): Post
    {
        return $this->posts->publish($post);
    }
}
