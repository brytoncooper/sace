<?php

use App\Models\Post;

if (! function_exists('post_url')) {
    /**
     * Public URL of a post.
     */
    function post_url(Post $post, bool $absolute = true): string
    {
        return route('posts.show', $post, $absolute);
    }
}

const BLOG_NAME = 'Acme Blog';

define('BLOG_VERSION', '1.0.0');
