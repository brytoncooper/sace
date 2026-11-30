<!DOCTYPE html>
<html lang="{{ str_replace('_', '-', app()->getLocale()) }}">
    <head>
        <title>{{ config('app.name') }}</title>
    </head>
    <body>
        @if (Route::has('login'))
            <a href="{{ url('/dashboard') }}">Dashboard</a>
        @endif
        @php
            $broken = ;
        @endphp
    </body>
</html>
