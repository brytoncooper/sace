<?php

namespace App\Services;

use Illuminate\Support\Str;

class SlugGenerator
{
    public function generate(string $title, string $separator = '-'): string
    {
        return Str::slug($title, $separator);
    }
}
