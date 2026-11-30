<?php

namespace Tests\Feature;

use App\Models\Post;
use App\Models\User;
use Illuminate\Foundation\Testing\RefreshDatabase;
use Tests\TestCase;

class PostTest extends TestCase
{
    use RefreshDatabase;

    public function test_it_lists_published_posts(): void
    {
        $user = User::factory()->create();
        Post::factory()->for($user, 'author')->create();

        $this->getJson('/api/posts')->assertOk();
    }
}
