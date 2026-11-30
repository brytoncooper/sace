<?php

declare(strict_types=1);

use Sace\PhpAdapter\Layout;
use Sace\PhpAdapter\Model;
use Sace\PhpAdapter\View;

/** project(split(file)) must reproduce the file byte for byte. */
function roundTrip(string $src): array
{
    $layout = Layout::split($src);
    $members = array_map(static fn ($m) => ['symbol_id' => null, 'body' => $m['text'], 'kind' => $m['kind']], $layout['members']);
    $text = Layout::join($layout['header'], $members, null)['text'];
    T::eq($src, $text, 'round trip');
    return $layout;
}

return [
    'psr12 class file splits into header entries and one class' => function () {
        $l = roundTrip("<?php\n\ndeclare(strict_types=1);\n\nnamespace App\\Models;\n\nuse A\\B;\nuse C\\D as E;\n\nfinal class Foo extends B\n{\n}\n");
        T::eq(['<?php', 'declare(strict_types=1);', 'namespace App\\Models;', 'use A\\B;', 'use C\\D as E;'], $l['header']);
        T::eq('class', $l['members'][0]['kind']);
        T::eq("final class Foo extends B\n{\n}", $l['members'][0]['text']);
        T::eq(false, $l['opaque']);
    },
    'non-default gaps survive as trailing whitespace' => function () {
        $l = roundTrip("<?php\nnamespace App;\nuse A;\n\n\nuse B;\nclass X {}\n\n\n\nfunction f() {}\n\n");
        T::eq("<?php\n", $l['header'][0]);
        T::eq("use A;\n\n\n", $l['header'][2]);
        T::eq("class X {}\n\n\n\n", $l['members'][0]['text']);
        T::eq("function f() {}\n\n", $l['members'][1]['text']);
    },
    'open tag on the same line as declare' => function () {
        $l = roundTrip("<?php declare(strict_types=1);\n\nnamespace App;\n\nclass X {}\n");
        T::eq('<?php ', $l['header'][0]);
    },
    'crlf line endings round trip' => function () {
        roundTrip("<?php\r\n\r\nnamespace App;\r\n\r\nuse A;\r\nuse B;\r\n\r\nclass X\r\n{\r\n}\r\n");
    },
    'file docblock, attributes and phpdoc stay with their symbol' => function () {
        $l = roundTrip("<?php\n\n/**\n * License.\n */\n\nnamespace App;\n\nuse A;\n\n/**\n * Doc.\n * @mixin B\n */\n#[AsCommand(name: 'x')]\n#[\\Override]\nfinal class X {}\n");
        T::contains('License', $l['header'][1]);
        T::true(str_starts_with($l['members'][0]['text'], "/**\n * Doc."), 'doc first');
        T::contains("#[AsCommand(name: 'x')]", $l['members'][0]['text']);
        T::eq("Doc.\n@mixin B", $l['members'][0]['doc']);
    },
    'trailing same-line comments stay on their line owner' => function () {
        $l = roundTrip("<?php\n\nuse A; // why\nuse B;\n\nconst X = 1; // one\n\nconst Y = 2;\n// end of file\n");
        T::eq('use A; // why', $l['header'][1]);
        T::eq('const X = 1; // one', $l['members'][0]['text']);
        T::eq("const Y = 2;\n// end of file", $l['members'][1]['text']);
    },
    'class body use (traits) is not a header import' => function () {
        $l = roundTrip("<?php\n\nnamespace App\\Models;\n\nuse Illuminate\\Database\\Eloquent\\Model;\nuse Illuminate\\Database\\Eloquent\\SoftDeletes;\n\nclass Post extends Model\n{\n    use SoftDeletes, HasFactory;\n}\n");
        T::eq(3, count($l['header']) - 1, 'namespace + 2 imports after the open tag');
        T::contains('use SoftDeletes, HasFactory;', $l['members'][0]['text']);
    },
    'group use, use function and use const are header entries' => function () {
        $l = roundTrip("<?php\n\nnamespace App;\n\nuse App\\Models\\{User, Post};\nuse function App\\Support\\helper;\nuse const App\\Support\\LIMIT;\n\nclass X {}\n");
        T::eq(['<?php', 'namespace App;', 'use App\\Models\\{User, Post};', 'use function App\\Support\\helper;', 'use const App\\Support\\LIMIT;'], $l['header']);
    },
    'route statements group by blank-line paragraphs' => function () {
        $l = roundTrip("<?php\n\nuse Illuminate\\Support\\Facades\\Route;\n\nRoute::get('/a', fn () => 1);\nRoute::get('/b', fn () => 2);\n\nRoute::get('/c', fn () => 3);\n");
        T::eq(2, count($l['members']));
        T::eq('statement', $l['members'][0]['kind']);
        T::contains("Route::get('/b'", $l['members'][0]['text']);
    },
    'anonymous migration keeps return new class' => function () {
        $l = roundTrip("<?php\n\nuse Illuminate\\Database\\Migrations\\Migration;\n\nreturn new class extends Migration\n{\n    public function up(): void {}\n};\n");
        T::eq('anonymous_class', $l['members'][0]['kind']);
        T::eq('__return', $l['members'][0]['name']);
        T::true(str_starts_with($l['members'][0]['text'], 'return new class extends Migration'), 'return kept');
    },
    'config array file is one return symbol' => function () {
        $src = (string) file_get_contents(T::FIXTURE . '/config/app.php');
        $l = roundTrip($src);
        T::eq(['<?php'], $l['header']);
        T::eq('return', $l['members'][0]['kind']);
    },
    'helpers: guarded functions, const and define' => function () {
        $l = roundTrip((string) file_get_contents(T::FIXTURE . '/app/helpers.php'));
        T::eq([['function', 'post_url'], ['constant', 'BLOG_NAME'], ['constant', 'BLOG_VERSION']], array_map(static fn ($m) => [$m['kind'], $m['name']], $l['members']));
        T::eq('Public URL of a post.', $l['members'][0]['doc']);
    },
    'php 8 declarations: enum, readonly, abstract, interface, trait' => function () {
        $l = roundTrip("<?php\n\nnamespace App;\n\nenum S: string\n{\n    case A = 'a';\n}\n\nreadonly class R {}\n\nabstract class Ab {}\n\ninterface I {}\n\ntrait Tr {}\n");
        T::eq(['enum', 'class', 'class', 'interface', 'trait'], array_column($l['members'], 'kind'));
    },
    'a use import after a declaration stays in place' => function () {
        $l = roundTrip("<?php\n\nnamespace App;\n\nclass A {}\n\nuse B;\n\nclass C {}\n");
        T::eq(['class', 'import', 'class'], array_column($l['members'], 'kind'));
    },
    'inline html, closing tags and braced namespaces are opaque but exact' => function () {
        foreach ([
            "<html><?php echo 1; ?></html>\n",
            "<?php\n\nnamespace A {\n    class X {}\n}\n\nnamespace B {\n    class Y {}\n}\n",
            "<?php\n\nclass X {}\n?>\n",
            "<?php\n\nnamespace A;\n\nclass X {}\n\nnamespace B;\n\nclass Y {}\n",
            "<?php\n\nfunction broken( {\n",
            "\xEF\xBB\xBF<?php\n\nclass Bom {}\n",
        ] as $src) {
            $l = roundTrip($src);
            T::eq(true, $l['opaque'], 'opaque: ' . json_encode($src));
            T::eq('file', $l['members'][0]['kind']);
        }
    },
    'missing final newline is the one normalisation' => function () {
        $l = Layout::split("<?php\n\nclass X {}");
        $text = Layout::join($l['header'], [['symbol_id' => 's', 'body' => $l['members'][0]['text'], 'kind' => 'class']], null)['text'];
        T::eq("<?php\n\nclass X {}\n", $text);
    },
    'projection of engine edits stays valid php' => function () {
        // A container created by an agent with no header: open tag (and PSR-4 namespace) are synthesized.
        $j = Layout::join([], [['symbol_id' => 'a', 'body' => 'class A {}', 'kind' => 'class']], 'App\\Services');
        T::eq("<?php\n\nnamespace App\\Services;\n\nclass A {}\n", $j['text']);
        // A header with no open tag still gets one.
        $j = Layout::join(['namespace App;'], [['symbol_id' => 'a', 'body' => 'class A {}', 'kind' => 'class']], 'X');
        T::eq("<?php\n\nnamespace App;\n\nclass A {}\n", $j['text']);
        // Appending a new `use` import after the last one keeps the import block tight.
        $j = Layout::join(['<?php', 'namespace App;', 'use A;', 'use B;'], [['symbol_id' => 'a', 'body' => "class A {}", 'kind' => 'class']], null);
        T::contains("use A;\nuse B;\n\nclass A {}", $j['text']);
        // An empty container still opens PHP.
        T::eq("<?php\n", Layout::join([], [], null)['text']);
        // Byte maps cover the file exactly.
        $j = Layout::join(['<?php', 'namespace App;'], [['symbol_id' => 'a', 'body' => 'class A {}', 'kind' => 'class'], ['symbol_id' => 'b', 'body' => 'class B {}', 'kind' => 'class']], null);
        T::eq(strlen($j['text']), end($j['maps'])['end_byte']);
        T::eq('class B {}', substr($j['text'], $j['ranges']['b'][0], $j['ranges']['b'][1] - $j['ranges']['b'][0]));
    },
    'every fixture file projects byte for byte through the snapshot' => function () {
        $snap = T::fixture();
        $view = new View($snap, realpath(T::FIXTURE));
        foreach ($snap['containers'] as $cid => $c) {
            T::eq((string) file_get_contents(T::FIXTURE . '/' . $c['path_meta']), $view->project($cid)['text'], $c['path_meta']);
        }
    },
    'import(project(snapshot)) is the same snapshot' => function () {
        $snap = T::fixture();
        $view = new View($snap, realpath(T::FIXTURE));
        $dir = T::tempDir('reimport');
        copy(T::FIXTURE . '/composer.json', $dir . '/composer.json');
        foreach ($snap['containers'] as $cid => $c) {
            @mkdir(dirname($dir . '/' . $c['path_meta']), 0777, true);
            file_put_contents($dir . '/' . $c['path_meta'], $view->project($cid)['text']);
        }
        T::eq($snap['snapshot_id'], T::import($dir)['snapshot_id']);
        T::import(T::FIXTURE);
    },
    'canonical json matches serde_json escaping' => function () {
        T::eq('["a/b","\\u0001\\n\\t\\"\\\\","é ","' . "\u{2028}" . '"]', Model::canonicalJson(['a/b', "\x01\n\t\"\\", 'é ', "\u{2028}"]));
        T::eq('[{"container_id":"c","side_effect_only":false},true,0]', Model::canonicalJson([['container_id' => 'c', 'side_effect_only' => false], true, 0]));
    },
];
