//! Forge's project templates (the repo's `templates/` folder), embedded so the binary carries them on every OS.
//! Generated from templates/: (template id, path inside it, contents). Copier syntax, rendered by jinja.rs.

pub const FILES: &[(&str, &str, &str)] = &[
    (r#"astro-static"#, r#".gitignore"#, r#"node_modules/
dist/
.env
.env.*
!.env.example
*.log
.DS_Store
.astro/
"#),
    (r#"astro-static"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A static Astro site. `npm run dev` starts it with hot reload; `npm run build` writes `dist/`.

Made from Forge's `astro-static` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"astro-static"#, r#"astro.config.mjs.jinja"#, r#"import { defineConfig } from 'astro/config';

export default defineConfig({
  server: { port: Number(process.env.PORT ?? {{ port }}) },
});
"#),
    (r#"astro-static"#, r#"copier.yml"#, r#"# Forge template: Astro (static site). Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 4321
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"astro-static"#, r#"package.json.jinja"#, r#"{
  "name": "{{ project_name | lower }}",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "scripts": {
    "dev": "astro dev",
    "build": "astro build",
    "preview": "astro preview"
  },
  "dependencies": {
    "astro": "^5.14.0"
  }
}
"#),
    (r#"astro-static"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"astro-static"#, r#"src/pages/index.astro.jinja"#, r#"---
const title = '{{ project_name }}';
---
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <title>{title}</title>
  </head>
  <body style="font-family: system-ui; padding: 32px">
    <h1>{title}</h1>
    <p>Edit src/pages/index.astro and save: the page reloads.</p>
  </body>
</html>
"#),
    (r#"django"#, r#".env.example"#, r#"DJANGO_SECRET_KEY=
"#),
    (r#"django"#, r#".gitignore"#, r#".venv/
__pycache__/
*.pyc
.env
.env.*
!.env.example
.DS_Store
db.sqlite3
"#),
    (r#"django"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A Django project. `uv run python manage.py runserver {{ port }}` starts it (uv makes the virtualenv).
`GET /health` answers `{"ok": true}`. It reads `DJANGO_SECRET_KEY` (a dev one is used when unset).

Made from Forge's `django` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"django"#, r#"copier.yml"#, r#"# Forge template: Django. Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 8000
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"django"#, r#"manage.py"#, r#"#!/usr/bin/env python
import os
import sys

if __name__ == "__main__":
    os.environ.setdefault("DJANGO_SETTINGS_MODULE", "config.settings")
    from django.core.management import execute_from_command_line

    execute_from_command_line(sys.argv)
"#),
    (r#"django"#, r#"pyproject.toml.jinja"#, r#"[project]
name = "{{ app_name }}"
version = "0.1.0"
requires-python = ">=3.10"
dependencies = [
    "django>=5.2",
]

[tool.uv]
package = false
"#),
    (r#"django"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"django"#, r#"config/__init__.py"#, r#""#),
    (r#"django"#, r#"config/settings.py"#, r#"import os
from pathlib import Path

BASE_DIR = Path(__file__).resolve().parent.parent
SECRET_KEY = os.environ.get("DJANGO_SECRET_KEY", "dev-only-not-secret")
DEBUG = os.environ.get("DJANGO_DEBUG", "1") == "1"
ALLOWED_HOSTS = ["127.0.0.1", "localhost"]
INSTALLED_APPS = ["django.contrib.contenttypes", "django.contrib.staticfiles"]
MIDDLEWARE = ["django.middleware.common.CommonMiddleware"]
ROOT_URLCONF = "config.urls"
WSGI_APPLICATION = "config.wsgi.application"
DATABASES = {"default": {"ENGINE": "django.db.backends.sqlite3", "NAME": BASE_DIR / "db.sqlite3"}}
STATIC_URL = "static/"
USE_TZ = True
"#),
    (r#"django"#, r#"config/urls.py.jinja"#, r#"from django.http import JsonResponse
from django.urls import path


def health(_request):
    return JsonResponse({"ok": True})


def root(_request):
    return JsonResponse({"hello": "{{ project_name }}"})


urlpatterns = [path("health", health), path("", root)]
"#),
    (r#"django"#, r#"config/wsgi.py"#, r#"import os

from django.core.wsgi import get_wsgi_application

os.environ.setdefault("DJANGO_SETTINGS_MODULE", "config.settings")
application = get_wsgi_application()
"#),
    (r#"electron-vite"#, r#".gitignore"#, r#"node_modules/
dist/
.env
.env.*
!.env.example
*.log
.DS_Store
out/
"#),
    (r#"electron-vite"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A desktop app. `npm run dev` serves the window with Vite on `PORT` ({{ port }} by default);
`npm run app` opens it in Electron (on WSL it opens on the Windows side through WSLg).

Made from Forge's `electron-vite` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"electron-vite"#, r#"copier.yml"#, r#"# Forge template: Electron + Vite. Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 5174
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"electron-vite"#, r#"index.html.jinja"#, r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <title>{{ project_name }}</title>
  </head>
  <body style="font-family: system-ui; padding: 32px">
    <h1>{{ project_name }}</h1>
    <script type="module" src="/src/main.js"></script>
  </body>
</html>
"#),
    (r#"electron-vite"#, r#"main.cjs.jinja"#, r#"const { app, BrowserWindow } = require('electron');

const url = process.env.APP_URL ?? `http://127.0.0.1:${process.env.PORT ?? {{ port }}}`;

app.whenReady().then(() => {
  const win = new BrowserWindow({ width: 1000, height: 700 });
  void win.loadURL(url);
});
app.on('window-all-closed', () => app.quit());
"#),
    (r#"electron-vite"#, r#"package.json.jinja"#, r#"{
  "name": "{{ project_name | lower }}",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "scripts": {
    "dev": "vite",
    "app": "electron .",
    "build": "vite build"
  },
  "dependencies": {},
  "devDependencies": {
    "electron": "^38.2.0",
    "vite": "^7.1.0"
  },
  "main": "main.cjs"
}
"#),
    (r#"electron-vite"#, r#"vite.config.js.jinja"#, r#"import { defineConfig } from 'vite';

export default defineConfig({
  server: { port: Number(process.env.PORT ?? {{ port }}), strictPort: true },
});
"#),
    (r#"electron-vite"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"electron-vite"#, r#"src/main.js"#, r#"document.body.insertAdjacentHTML('beforeend', `<p>Running at ${location.href}</p>`);
"#),
    (r#"empty"#, r#".gitignore"#, r#"node_modules/
dist/
.env
.env.*
!.env.example
*.log
.DS_Store
"#),
    (r#"empty"#, r#"README.md.jinja"#, r#"# {{ project_name }}

Started from Forge.
"#),
    (r#"empty"#, r#"copier.yml"#, r#"# Forge template: Empty. Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"empty"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"expo-app"#, r#".env.example"#, r#"EXPO_PUBLIC_API_URL=
"#),
    (r#"expo-app"#, r#".gitignore"#, r#"node_modules/
dist/
.env
.env.*
!.env.example
*.log
.DS_Store
.expo/
"#),
    (r#"expo-app"#, r#"App.js.jinja"#, r#"import { StatusBar } from 'expo-status-bar';
import { StyleSheet, Text, View } from 'react-native';

export default function App() {
  return (
    <View style={styles.container}>
      <Text>{{ project_name }}</Text>
      <StatusBar style="auto" />
    </View>
  );
}

const styles = StyleSheet.create({
  container: { flex: 1, alignItems: 'center', justifyContent: 'center' },
});
"#),
    (r#"expo-app"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A mobile app with Expo. `npx expo start --port {{ port }}` starts Metro; scan the QR code with Expo Go
on your phone (same Wi-Fi or tailnet). The API it calls is `EXPO_PUBLIC_API_URL`.

Made from Forge's `expo-app` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"expo-app"#, r#"app.json.jinja"#, r#"{
  "expo": {
    "name": "{{ project_name }}",
    "slug": "{{ project_name | lower }}",
    "version": "0.1.0"
  }
}
"#),
    (r#"expo-app"#, r#"copier.yml"#, r#"# Forge template: Expo app (React Native). Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 8081
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"expo-app"#, r#"package.json.jinja"#, r#"{
  "name": "{{ project_name | lower }}",
  "version": "0.1.0",
  "private": true,
  "scripts": {
    "dev": "expo start",
    "android": "expo start --android",
    "ios": "expo start --ios"
  },
  "dependencies": {
    "expo": "~54.0.0",
    "react": "19.1.0",
    "react-native": "0.81.4",
    "expo-status-bar": "~3.0.8"
  },
  "main": "node_modules/expo/AppEntry.js"
}
"#),
    (r#"expo-app"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"express-prisma-postgres"#, r#".env.example"#, r#"PORT=
DATABASE_URL=
"#),
    (r#"express-prisma-postgres"#, r#".gitignore"#, r#"node_modules/
dist/
.env
.env.*
!.env.example
*.log
.DS_Store
"#),
    (r#"express-prisma-postgres"#, r#"README.md.jinja"#, r#"# {{ project_name }}

An Express API with Prisma on Postgres. `npm run dev` starts it on `PORT` ({{ port }} by default).
It reads `DATABASE_URL`; `npx prisma migrate dev` makes the tables from `prisma/schema.prisma`.
`GET /health` says whether the database answers.

Made from Forge's `express-prisma-postgres` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"express-prisma-postgres"#, r#"copier.yml"#, r#"# Forge template: Express + Prisma + Postgres. Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 3000
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"express-prisma-postgres"#, r#"index.js.jinja"#, r#"import express from 'express';
import { PrismaClient } from '@prisma/client';

const prisma = new PrismaClient();
const app = express();
app.use(express.json());

app.get('/health', async (_req, res) => {
  const database = await prisma.$queryRaw`SELECT 1`.then(() => true).catch(() => false);
  res.json({ ok: true, database });
});
app.get('/items', async (_req, res) => res.json(await prisma.item.findMany()));

const port = Number(process.env.PORT ?? {{ port }});
app.listen(port, () => console.log(`{{ project_name }} listening on http://127.0.0.1:${port}`));
"#),
    (r#"express-prisma-postgres"#, r#"package.json.jinja"#, r#"{
  "name": "{{ project_name | lower }}",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "scripts": {
    "dev": "prisma generate && node --watch index.js",
    "start": "node index.js",
    "postinstall": "prisma generate"
  },
  "dependencies": {
    "express": "^5.1.0",
    "@prisma/client": "^6.16.0"
  },
  "devDependencies": {
    "prisma": "^6.16.0"
  }
}
"#),
    (r#"express-prisma-postgres"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"express-prisma-postgres"#, r#"prisma/schema.prisma"#, r#"generator client {
  provider = "prisma-client-js"
}

datasource db {
  provider = "postgresql"
  url      = env("DATABASE_URL")
}

model Item {
  id        Int      @id @default(autoincrement())
  name      String
  createdAt DateTime @default(now())
}
"#),
    (r#"fastapi-postgres"#, r#".env.example"#, r#"PORT=
DATABASE_URL=
"#),
    (r#"fastapi-postgres"#, r#".gitignore"#, r#".venv/
__pycache__/
*.pyc
.env
.env.*
!.env.example
.DS_Store
"#),
    (r#"fastapi-postgres"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A FastAPI app on Postgres. `uv run uvicorn main:app --reload --port {{ port }}` starts it.
It reads `DATABASE_URL` (Forge makes the database and fills it). `GET /health` says whether Postgres answers.

Made from Forge's `fastapi-postgres` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"fastapi-postgres"#, r#"copier.yml"#, r#"# Forge template: FastAPI + Postgres. Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 8000
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"fastapi-postgres"#, r#"main.py.jinja"#, r#"import os

import psycopg
from fastapi import FastAPI

app = FastAPI(title="{{ project_name }}")


def database_answers() -> bool:
    url = os.environ.get("DATABASE_URL")
    if not url:
        return False
    try:
        with psycopg.connect(url, connect_timeout=3) as conn:
            conn.execute("SELECT 1")
        return True
    except psycopg.Error:
        return False


@app.get("/health")
def health():
    return {"ok": True, "database": database_answers()}


@app.get("/")
def root():
    return {"hello": "{{ project_name }}"}


if __name__ == "__main__":
    import uvicorn

    uvicorn.run(app, host="127.0.0.1", port=int(os.environ.get("PORT", "{{ port }}")))
"#),
    (r#"fastapi-postgres"#, r#"pyproject.toml.jinja"#, r#"[project]
name = "{{ app_name }}"
version = "0.1.0"
requires-python = ">=3.10"
dependencies = [
    "fastapi>=0.115",
    "uvicorn[standard]>=0.30",
    "psycopg[binary]>=3.2",
]

[tool.uv]
package = false
"#),
    (r#"fastapi-postgres"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"go-chi"#, r#".env.example"#, r#"PORT=
"#),
    (r#"go-chi"#, r#".gitignore"#, r#"/{{ app_name }}
.env
.env.*
!.env.example
"#),
    (r#"go-chi"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A Go API with chi. `go run .` starts it on `PORT` ({{ port }} by default).
`GET /health` answers `{"ok": true}`.

Made from Forge's `go-chi` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"go-chi"#, r#"copier.yml"#, r#"# Forge template: Go API (chi). Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 8080
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"go-chi"#, r#"go.mod.jinja"#, r#"module {{ app_name }}

go 1.22

require github.com/go-chi/chi/v5 v5.2.3
"#),
    (r#"go-chi"#, r#"main.go.jinja"#, r#"package main

import (
	"encoding/json"
	"log"
	"net/http"
	"os"

	"github.com/go-chi/chi/v5"
	"github.com/go-chi/chi/v5/middleware"
)

func main() {
	r := chi.NewRouter()
	r.Use(middleware.Logger)
	r.Get("/health", func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]bool{"ok": true})
	})
	port := os.Getenv("PORT")
	if port == "" {
		port = "{{ port }}"
	}
	log.Printf("{{ project_name }} listening on http://127.0.0.1:%s", port)
	log.Fatal(http.ListenAndServe("127.0.0.1:"+port, r))
}
"#),
    (r#"go-chi"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"laravel"#, r#".env.example"#, r#"APP_KEY=
APP_ENV=
APP_DEBUG=
"#),
    (r#"laravel"#, r#".gitignore"#, r#"/vendor/
/node_modules/
.env
.env.*
!.env.example
/storage/*.key
"#),
    (r#"laravel"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A slim Laravel app. `composer install`, then `php artisan serve --port={{ port }}`.
`GET /up` is Laravel's health route; `GET /health` answers `{"ok": true}`. It needs `APP_KEY`
(`php artisan key:generate --show` prints one: give it to Forge, never commit it).

Made from Forge's `laravel` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"laravel"#, r#"artisan"#, r#"#!/usr/bin/env php
<?php

use Symfony\Component\Console\Input\ArgvInput;

define('LARAVEL_START', microtime(true));

require __DIR__.'/vendor/autoload.php';

$status = (require_once __DIR__.'/bootstrap/app.php')->handleCommand(new ArgvInput);

exit($status);
"#),
    (r#"laravel"#, r#"composer.json.jinja"#, r#"{
    "name": "app/{{ project_name | lower }}",
    "type": "project",
    "require": {
        "php": "^8.2",
        "laravel/framework": "^12.0"
    },
    "autoload": {
        "psr-4": {
            "App\\": "app/"
        }
    },
    "config": {
        "optimize-autoloader": true,
        "sort-packages": true
    },
    "minimum-stability": "stable",
    "prefer-stable": true
}
"#),
    (r#"laravel"#, r#"copier.yml"#, r#"# Forge template: Laravel (PHP). Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 8000
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"laravel"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"laravel"#, r#"bootstrap/app.php"#, r#"<?php

use Illuminate\Foundation\Application;
use Illuminate\Foundation\Configuration\Exceptions;
use Illuminate\Foundation\Configuration\Middleware;

return Application::configure(basePath: dirname(__DIR__))
    ->withRouting(
        web: __DIR__.'/../routes/web.php',
        health: '/up',
    )
    ->withMiddleware(function (Middleware $middleware) {
        //
    })
    ->withExceptions(function (Exceptions $exceptions) {
        //
    })->create();
"#),
    (r#"laravel"#, r#"bootstrap/providers.php"#, r#"<?php

return [];
"#),
    (r#"laravel"#, r#"bootstrap/cache/.gitignore"#, r#"*
!.gitignore
"#),
    (r#"laravel"#, r#"public/index.php"#, r#"<?php

use Illuminate\Http\Request;

define('LARAVEL_START', microtime(true));

require __DIR__.'/../vendor/autoload.php';

(require_once __DIR__.'/../bootstrap/app.php')->handleRequest(Request::capture());
"#),
    (r#"laravel"#, r#"routes/web.php.jinja"#, r#"<?php

use Illuminate\Support\Facades\Route;

Route::get('/health', fn () => ['ok' => true]);
Route::get('/', fn () => ['hello' => '{{ project_name }}']);
"#),
    (r#"laravel"#, r#"storage/app/.gitignore"#, r#"*
!.gitignore
"#),
    (r#"laravel"#, r#"storage/framework/cache/.gitignore"#, r#"*
!.gitignore
"#),
    (r#"laravel"#, r#"storage/framework/sessions/.gitignore"#, r#"*
!.gitignore
"#),
    (r#"laravel"#, r#"storage/framework/views/.gitignore"#, r#"*
!.gitignore
"#),
    (r#"laravel"#, r#"storage/logs/.gitignore"#, r#"*
!.gitignore
"#),
    (r#"mcp-server"#, r#".env.example"#, r#"PORT=
"#),
    (r#"mcp-server"#, r#".gitignore"#, r#"node_modules/
dist/
.env
.env.*
!.env.example
*.log
.DS_Store
"#),
    (r#"mcp-server"#, r#"README.md.jinja"#, r#"# {{ project_name }}

An MCP server over HTTP (Streamable HTTP, stateless). `npm run dev` serves it at `http://127.0.0.1:$PORT/mcp`;
add that URL to Claude Code with `claude mcp add --transport http {{ project_name }} <url>`.

Made from Forge's `mcp-server` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"mcp-server"#, r#"copier.yml"#, r#"# Forge template: MCP server (Node, HTTP). Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 3100
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"mcp-server"#, r#"index.js.jinja"#, r#"import express from 'express';
import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { StreamableHTTPServerTransport } from '@modelcontextprotocol/sdk/server/streamableHttp.js';
import { z } from 'zod';

/** One server per request (stateless): add your tools here. */
function server() {
  const mcp = new McpServer({ name: '{{ project_name }}', version: '0.1.0' });
  mcp.registerTool(
    'hello',
    { description: 'Says hello', inputSchema: { name: z.string() } },
    async ({ name }) => ({ content: [{ type: 'text', text: `Hello, ${name}!` }] }),
  );
  return mcp;
}

const app = express();
app.use(express.json());
app.get('/health', (_req, res) => res.json({ ok: true }));
app.post('/mcp', async (req, res) => {
  const mcp = server();
  const transport = new StreamableHTTPServerTransport({ sessionIdGenerator: undefined });
  res.on('close', () => {
    void transport.close();
    void mcp.close();
  });
  await mcp.connect(transport);
  await transport.handleRequest(req, res, req.body);
});

const port = Number(process.env.PORT ?? {{ port }});
app.listen(port, () => console.log(`{{ project_name }} MCP server on http://127.0.0.1:${port}/mcp`));
"#),
    (r#"mcp-server"#, r#"package.json.jinja"#, r#"{
  "name": "{{ project_name | lower }}",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "scripts": {
    "dev": "node --watch index.js",
    "start": "node index.js"
  },
  "dependencies": {
    "@modelcontextprotocol/sdk": "^1.20.0",
    "express": "^5.1.0",
    "zod": "^3.25.0"
  }
}
"#),
    (r#"mcp-server"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"nestjs"#, r#".env.example"#, r#"PORT=
"#),
    (r#"nestjs"#, r#".gitignore"#, r#"node_modules/
dist/
.env
.env.*
!.env.example
*.log
.DS_Store
"#),
    (r#"nestjs"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A NestJS API. `npm run start:dev` starts it on `PORT` ({{ port }} by default) and restarts on save.
`GET /health` answers `{"ok": true}`.

Made from Forge's `nestjs` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"nestjs"#, r#"copier.yml"#, r#"# Forge template: NestJS API. Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 3000
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"nestjs"#, r#"nest-cli.json"#, r#"{
  "$schema": "https://json.schemastore.org/nest-cli",
  "collection": "@nestjs/schematics",
  "sourceRoot": "src"
}
"#),
    (r#"nestjs"#, r#"package.json.jinja"#, r#"{
  "name": "{{ project_name | lower }}",
  "version": "0.1.0",
  "private": true,
  "scripts": {
    "start:dev": "nest start --watch",
    "build": "nest build",
    "start": "node dist/main.js"
  },
  "dependencies": {
    "@nestjs/common": "^11.1.0",
    "@nestjs/core": "^11.1.0",
    "@nestjs/platform-express": "^11.1.0",
    "reflect-metadata": "^0.2.2",
    "rxjs": "^7.8.2"
  },
  "devDependencies": {
    "@nestjs/cli": "^11.0.10",
    "typescript": "^5.9.0",
    "@types/node": "^24.0.0"
  }
}
"#),
    (r#"nestjs"#, r#"tsconfig.json"#, r#"{
  "compilerOptions": {
    "module": "commonjs",
    "target": "ES2022",
    "outDir": "./dist",
    "rootDir": "./src",
    "emitDecoratorMetadata": true,
    "experimentalDecorators": true,
    "esModuleInterop": true,
    "skipLibCheck": true,
    "strict": true
  },
  "include": ["src"]
}
"#),
    (r#"nestjs"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"nestjs"#, r#"src/app.module.ts"#, r#"import { Module } from '@nestjs/common';
import { HealthController } from './health.controller';

@Module({ controllers: [HealthController] })
export class AppModule {}
"#),
    (r#"nestjs"#, r#"src/health.controller.ts"#, r#"import { Controller, Get } from '@nestjs/common';

@Controller()
export class HealthController {
  @Get('health')
  health() {
    return { ok: true };
  }
}
"#),
    (r#"nestjs"#, r#"src/main.ts.jinja"#, r#"import 'reflect-metadata';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module';

async function main() {
  const app = await NestFactory.create(AppModule);
  const port = Number(process.env.PORT ?? {{ port }});
  await app.listen(port, '127.0.0.1');
  console.log(`{{ project_name }} listening on http://127.0.0.1:${port}`);
}
void main();
"#),
    (r#"nextjs"#, r#".env.example"#, r#"NEXT_PUBLIC_API_URL=
"#),
    (r#"nextjs"#, r#".gitignore"#, r#"node_modules/
dist/
.env
.env.*
!.env.example
*.log
.DS_Store
.next/
next-env.d.ts
"#),
    (r#"nextjs"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A Next.js app (App Router). `npm run dev` starts it on `PORT` ({{ port }} by default).
`GET /api/health` answers `{"ok": true}`.

Made from Forge's `nextjs` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"nextjs"#, r#"copier.yml"#, r#"# Forge template: Next.js. Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 3000
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"nextjs"#, r#"next.config.mjs"#, r#"/** @type {import('next').NextConfig} */
const nextConfig = {};

export default nextConfig;
"#),
    (r#"nextjs"#, r#"package.json.jinja"#, r#"{
  "name": "{{ project_name | lower }}",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "scripts": {
    "dev": "next dev",
    "build": "next build",
    "start": "next start"
  },
  "dependencies": {
    "next": "^15.5.0",
    "react": "^19.1.0",
    "react-dom": "^19.1.0"
  }
}
"#),
    (r#"nextjs"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"nextjs"#, r#"app/layout.js.jinja"#, r#"export const metadata = { title: '{{ project_name }}' };

export default function RootLayout({ children }) {
  return (
    <html lang="en">
      <body style={{ '{{' }} fontFamily: 'system-ui', padding: 32 {{ '}}' }}>{children}</body>
    </html>
  );
}
"#),
    (r#"nextjs"#, r#"app/page.js.jinja"#, r#"export default function Home() {
  return (
    <main>
      <h1>{{ project_name }}</h1>
      <p>Edit app/page.js and save: the page reloads.</p>
    </main>
  );
}
"#),
    (r#"nextjs"#, r#"app/api/health/route.js"#, r#"export function GET() {
  return Response.json({ ok: true });
}
"#),
    (r#"node-api"#, r#".env.example"#, r#"PORT=
"#),
    (r#"node-api"#, r#".gitignore"#, r#"node_modules/
dist/
.env
.env.*
!.env.example
*.log
.DS_Store
"#),
    (r#"node-api"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A small Express API. `npm run dev` starts it on `PORT` ({{ port }} by default) and restarts on save.
`GET /health` answers `{"ok": true}`.

Made from Forge's `node-api` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"node-api"#, r#"copier.yml"#, r#"# Forge template: Node API (Express). Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 3000
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"node-api"#, r#"index.js.jinja"#, r#"import express from 'express';

const app = express();
app.use(express.json());

app.get('/health', (_req, res) => res.json({ ok: true }));
app.get('/', (_req, res) => res.json({ hello: '{{ project_name }}' }));

const port = Number(process.env.PORT ?? {{ port }});
app.listen(port, () => console.log(`{{ project_name }} listening on http://127.0.0.1:${port}`));
"#),
    (r#"node-api"#, r#"package.json.jinja"#, r#"{
  "name": "{{ project_name | lower }}",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "scripts": {
    "dev": "node --watch index.js",
    "start": "node index.js"
  },
  "dependencies": {
    "express": "^5.1.0"
  }
}
"#),
    (r#"node-api"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"phoenix"#, r#".env.example"#, r#"PORT=
"#),
    (r#"phoenix"#, r#".gitignore"#, r#"/_build/
/deps/
.env
.env.*
!.env.example
"#),
    (r#"phoenix"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A slim Phoenix API. `mix deps.get`, then `mix phx.server` starts it on `PORT` ({{ port }} by default).
`GET /health` answers `{"ok": true}`.

Made from Forge's `phoenix` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"phoenix"#, r#"copier.yml"#, r#"# Forge template: Phoenix (Elixir). Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 4000
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
module_name:
  type: str
  default: "{{ project_name.replace('-', ' ').replace('_', ' ').replace('.', ' ').title().replace(' ', '') }}"
  when: false
"#),
    (r#"phoenix"#, r#"mix.exs.jinja"#, r#"defmodule {{ module_name }}.MixProject do
  use Mix.Project

  def project do
    [app: :{{ app_name }}, version: "0.1.0", elixir: "~> 1.15", deps: deps()]
  end

  def application do
    [mod: { {{- module_name }}.Application, []}, extra_applications: [:logger]]
  end

  defp deps do
    [{:phoenix, "~> 1.8"}, {:bandit, "~> 1.5"}, {:jason, "~> 1.4"}]
  end
end
"#),
    (r#"phoenix"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"phoenix"#, r#"config/config.exs.jinja"#, r#"import Config

config :{{ app_name }}, {{ module_name }}Web.Endpoint,
  adapter: Bandit.PhoenixAdapter,
  secret_key_base: String.duplicate("dev-only-not-secret-", 4),
  server: true

config :phoenix, :json_library, Jason
"#),
    (r#"phoenix"#, r#"config/runtime.exs.jinja"#, r#"import Config

config :{{ app_name }}, {{ module_name }}Web.Endpoint,
  http: [ip: {127, 0, 0, 1}, port: String.to_integer(System.get_env("PORT") || "{{ port }}")]
"#),
    (r#"phoenix"#, r#"lib/{{ app_name }}/application.ex.jinja"#, r#"defmodule {{ module_name }}.Application do
  use Application

  @impl true
  def start(_type, _args) do
    Supervisor.start_link([{{ module_name }}Web.Endpoint], strategy: :one_for_one, name: {{ module_name }}.Supervisor)
  end
end
"#),
    (r#"phoenix"#, r#"lib/{{ app_name }}_web/endpoint.ex.jinja"#, r#"defmodule {{ module_name }}Web.Endpoint do
  use Phoenix.Endpoint, otp_app: :{{ app_name }}

  plug Plug.Parsers, parsers: [:json], json_decoder: Jason
  plug {{ module_name }}Web.Router
end
"#),
    (r#"phoenix"#, r#"lib/{{ app_name }}_web/health_controller.ex.jinja"#, r#"defmodule {{ module_name }}Web.HealthController do
  use Phoenix.Controller, formats: [:json]

  def show(conn, _params), do: json(conn, %{ok: true})
end
"#),
    (r#"phoenix"#, r#"lib/{{ app_name }}_web/router.ex.jinja"#, r#"defmodule {{ module_name }}Web.Router do
  use Phoenix.Router

  get "/health", {{ module_name }}Web.HealthController, :show
end
"#),
    (r#"python-api"#, r#".env.example"#, r#"PORT=
"#),
    (r#"python-api"#, r#".gitignore"#, r#".venv/
__pycache__/
*.pyc
.env
.env.*
!.env.example
.DS_Store
"#),
    (r#"python-api"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A FastAPI app. `uv run uvicorn main:app --reload --port {{ port }}` starts it (uv makes the virtualenv).
`GET /health` answers `{"ok": true}`.

Made from Forge's `python-api` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"python-api"#, r#"copier.yml"#, r#"# Forge template: Python API (FastAPI). Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 8000
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"python-api"#, r#"main.py.jinja"#, r#"import os

from fastapi import FastAPI

app = FastAPI(title="{{ project_name }}")


@app.get("/health")
def health():
    return {"ok": True}


@app.get("/")
def root():
    return {"hello": "{{ project_name }}"}


if __name__ == "__main__":
    import uvicorn

    uvicorn.run(app, host="127.0.0.1", port=int(os.environ.get("PORT", "{{ port }}")))
"#),
    (r#"python-api"#, r#"pyproject.toml.jinja"#, r#"[project]
name = "{{ app_name }}"
version = "0.1.0"
requires-python = ">=3.10"
dependencies = [
    "fastapi>=0.115",
    "uvicorn[standard]>=0.30",
]

[tool.uv]
package = false
"#),
    (r#"python-api"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"rails"#, r#".env.example"#, r#"PORT=
"#),
    (r#"rails"#, r#".gitignore"#, r#"/.bundle
/log/*
/tmp/*
.env
.env.*
!.env.example
"#),
    (r#"rails"#, r#"Gemfile"#, r#"source "https://rubygems.org"

gem "rails", "~> 8.0.3"
gem "puma", ">= 6.0"
"#),
    (r#"rails"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A slim Rails API. `bundle install`, then `bundle exec rails server -p {{ port }}`.
`GET /up` is Rails' health check; `GET /health` answers `{"ok": true}`.

Made from Forge's `rails` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"rails"#, r#"Rakefile"#, r#"require_relative "config/application"

Rails.application.load_tasks
"#),
    (r#"rails"#, r#"config.ru"#, r#"require_relative "config/environment"

run Rails.application
Rails.application.load_server
"#),
    (r#"rails"#, r#"copier.yml"#, r#"# Forge template: Ruby on Rails. Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 3000
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
module_name:
  type: str
  default: "{{ project_name.replace('-', ' ').replace('_', ' ').replace('.', ' ').title().replace(' ', '') }}"
  when: false
"#),
    (r#"rails"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"rails"#, r#"app/controllers/application_controller.rb"#, r#"class ApplicationController < ActionController::API
end
"#),
    (r#"rails"#, r#"app/controllers/health_controller.rb"#, r#"class HealthController < ApplicationController
  def show
    render json: { ok: true }
  end
end
"#),
    (r#"rails"#, r#"bin/rails"#, r#"#!/usr/bin/env ruby
APP_PATH = File.expand_path("../config/application", __dir__)
require_relative "../config/boot"
require "rails/commands"
"#),
    (r#"rails"#, r#"config/application.rb.jinja"#, r#"require_relative "boot"

require "rails"
require "action_controller/railtie"

Bundler.require(*Rails.groups)

module {{ module_name }}
  class Application < Rails::Application
    config.load_defaults 8.0
    config.api_only = true
    config.eager_load = false
    config.logger = ActiveSupport::Logger.new($stdout)
    config.hosts.clear
  end
end
"#),
    (r#"rails"#, r#"config/boot.rb"#, r#"ENV["BUNDLE_GEMFILE"] ||= File.expand_path("../Gemfile", __dir__)

require "bundler/setup"
"#),
    (r#"rails"#, r#"config/environment.rb"#, r#"require_relative "application"

Rails.application.initialize!
"#),
    (r#"rails"#, r#"config/routes.rb"#, r#"Rails.application.routes.draw do
  get "up" => "rails/health#show", as: :rails_health_check
  get "health" => "health#show"
end
"#),
    (r#"react-vite"#, r#".env.example"#, r#"VITE_API_URL=
"#),
    (r#"react-vite"#, r#".gitignore"#, r#"node_modules/
dist/
.env
.env.*
!.env.example
*.log
.DS_Store
"#),
    (r#"react-vite"#, r#"README.md.jinja"#, r#"# {{ project_name }}

React with Vite. `npm run dev` starts it with hot reload on `PORT` ({{ port }} by default).
The API it calls is `VITE_API_URL` (Forge fills it when you link it to a backend).

Made from Forge's `react-vite` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"react-vite"#, r#"copier.yml"#, r#"# Forge template: React (Vite). Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 5173
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"react-vite"#, r#"index.html.jinja"#, r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1.0" />
    <title>{{ project_name }}</title>
  </head>
  <body>
    <div id="root"></div>
    <script type="module" src="/src/main.jsx"></script>
  </body>
</html>
"#),
    (r#"react-vite"#, r#"package.json.jinja"#, r#"{
  "name": "{{ project_name | lower }}",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "scripts": {
    "dev": "vite",
    "build": "vite build",
    "preview": "vite preview"
  },
  "dependencies": {
    "react": "^19.1.0",
    "react-dom": "^19.1.0"
  },
  "devDependencies": {
    "vite": "^7.1.0",
    "@vitejs/plugin-react": "^5.0.0"
  }
}
"#),
    (r#"react-vite"#, r#"vite.config.js.jinja"#, r#"import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

export default defineConfig({
  plugins: [react()],
  server: { port: Number(process.env.PORT ?? {{ port }}), strictPort: true },
});
"#),
    (r#"react-vite"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"react-vite"#, r#"src/App.jsx.jinja"#, r#"import { useState } from 'react';

const page = { fontFamily: 'system-ui', padding: 32 };

export default function App() {
  const [count, setCount] = useState(0);
  return (
    <main style={page}>
      <h1>{{ project_name }}</h1>
      <button onClick={() => setCount((c) => c + 1)}>Clicked {count} times</button>
    </main>
  );
}
"#),
    (r#"react-vite"#, r#"src/main.jsx"#, r#"import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import App from './App.jsx';

createRoot(document.getElementById('root')).render(
  <StrictMode>
    <App />
  </StrictMode>,
);
"#),
    (r#"spring-boot"#, r#".env.example"#, r#"PORT=
"#),
    (r#"spring-boot"#, r#".gitignore"#, r#"target/
.env
.env.*
!.env.example
"#),
    (r#"spring-boot"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A Spring Boot web app. `mvn spring-boot:run` starts it on `PORT` ({{ port }} by default).
`GET /health` answers `{"ok": true}`.

Made from Forge's `spring-boot` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"spring-boot"#, r#"copier.yml"#, r#"# Forge template: Spring Boot (Java, Maven). Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 8080
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
package_name:
  type: str
  default: "app.{{ app_name }}"
  when: false
"#),
    (r#"spring-boot"#, r#"pom.xml.jinja"#, r#"<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
         xsi:schemaLocation="http://maven.apache.org/POM/4.0.0 https://maven.apache.org/xsd/maven-4.0.0.xsd">
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>org.springframework.boot</groupId>
    <artifactId>spring-boot-starter-parent</artifactId>
    <version>3.5.6</version>
    <relativePath/>
  </parent>
  <groupId>app</groupId>
  <artifactId>{{ project_name | lower }}</artifactId>
  <version>0.1.0</version>
  <properties>
    <java.version>21</java.version>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.springframework.boot</groupId>
      <artifactId>spring-boot-starter-web</artifactId>
    </dependency>
    <dependency>
      <groupId>org.springframework.boot</groupId>
      <artifactId>spring-boot-devtools</artifactId>
      <scope>runtime</scope>
      <optional>true</optional>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <groupId>org.springframework.boot</groupId>
        <artifactId>spring-boot-maven-plugin</artifactId>
      </plugin>
    </plugins>
  </build>
</project>
"#),
    (r#"spring-boot"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
    (r#"spring-boot"#, r#"src/main/java/app/{{ app_name }}/Application.java.jinja"#, r#"package {{ package_name }};

import java.util.Map;
import org.springframework.boot.SpringApplication;
import org.springframework.boot.autoconfigure.SpringBootApplication;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.RestController;

@SpringBootApplication
@RestController
public class Application {
  public static void main(String[] args) {
    SpringApplication.run(Application.class, args);
  }

  @GetMapping("/health")
  public Map<String, Boolean> health() {
    return Map.of("ok", true);
  }
}
"#),
    (r#"spring-boot"#, r#"src/main/resources/application.properties.jinja"#, r#"spring.application.name={{ project_name }}
server.address=127.0.0.1
server.port=${PORT:{{ port }}}
"#),
    (r#"worker-bullmq"#, r#".env.example"#, r#"PORT=
REDIS_URL=
"#),
    (r#"worker-bullmq"#, r#".gitignore"#, r#"node_modules/
dist/
.env
.env.*
!.env.example
*.log
.DS_Store
"#),
    (r#"worker-bullmq"#, r#"README.md.jinja"#, r#"# {{ project_name }}

A background worker for the BullMQ queue `jobs` on `REDIS_URL` (Forge connects it to Valkey).
`npm run dev` starts it; `GET /health` on `PORT` ({{ port }} by default) says whether the queue answers.

Made from Forge's `worker-bullmq` template. Settings it reads are listed in
`.env.example` (names only: Forge keeps the values in its vault).
"#),
    (r#"worker-bullmq"#, r#"copier.yml"#, r#"# Forge template: Worker (BullMQ on Valkey). Rendered with `uv tool run --from copier==9.10.3 copier copy`; a project made from
# it can pull later improvements with `copier update` (Forge: POST /api/projects/:id/template/update).
_min_copier_version: "9.0.0"
_templates_suffix: .jinja
_answers_file: .copier-answers.yml
_exclude:
  - copier.yml
  - .git
project_name:
  type: str
  help: Name of the project (folder name)
  default: app
port:
  type: int
  help: The port it serves on in dev (Forge passes PORT)
  default: 3200
app_name:
  type: str
  default: "{{ project_name | lower | replace('-', '_') | replace('.', '_') }}"
  when: false
"#),
    (r#"worker-bullmq"#, r#"package.json.jinja"#, r#"{
  "name": "{{ project_name | lower }}",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "scripts": {
    "dev": "node --watch worker.js",
    "start": "node worker.js"
  },
  "dependencies": {
    "bullmq": "^5.58.0"
  }
}
"#),
    (r#"worker-bullmq"#, r#"worker.js.jinja"#, r#"import http from 'node:http';
import { Worker } from 'bullmq';

const url = new URL(process.env.REDIS_URL ?? 'redis://127.0.0.1:6379');
const connection = {
  host: url.hostname,
  port: Number(url.port || 6379),
  username: url.username || undefined,
  password: url.password ? decodeURIComponent(url.password) : undefined,
  maxRetriesPerRequest: null,
};

const worker = new Worker(
  'jobs',
  async (job) => {
    console.log(`job ${job.id} (${job.name})`, job.data);
    return { done: true };
  },
  { connection },
);
worker.on('failed', (job, err) => console.error(`job ${job?.id} failed: ${err.message}`));

const port = Number(process.env.PORT ?? {{ port }});
http
  .createServer(async (req, res) => {
    if (req.url !== '/health') return res.writeHead(404).end();
    const queue = await worker.client.then((c) => c.ping()).then(() => true).catch(() => false);
    res.writeHead(200, { 'content-type': 'application/json' }).end(JSON.stringify({ ok: true, queue }));
  })
  .listen(port, '127.0.0.1', () => console.log(`{{ project_name }} worker, health on http://127.0.0.1:${port}/health`));
"#),
    (r#"worker-bullmq"#, r#"{{ _copier_conf.answers_file }}.jinja"#, r#"# Changes here will be overwritten by Copier (copier update). Don't edit by hand.
{{ _copier_answers|to_nice_yaml -}}
"#),
];
