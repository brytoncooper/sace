<?php

namespace App\Contracts;

use App\Models\Post;

interface PublishesPosts
{
    public function publish(Post $post, bool $notify = true): Post;
}
