<?php

namespace App\Domains\ProjectAssets\Actions;

final class ListProjectAssets
{
    /**
     * @return list<array{id: int, project_id: int}>
     */
    public function handle(int $projectId): array
    {
        return [['id' => 1, 'project_id' => $projectId]];
    }
}
