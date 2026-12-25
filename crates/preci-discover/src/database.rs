//! Whether the tests of a repo may use a database on this computer.
//!
//! A test that empties the database of the person who works here is the worst thing that preci could
//! run unasked. So a driver for a database server among the dependencies is enough, and so is a file
//! that names such a server. There are no exceptions: that hosted CI has no database, or that a test
//! has `unit` in its name, says nothing about what the test finds here.

use std::collections::HashSet;
use std::path::Path;

use serde_json::Value;

use crate::known;
use crate::text_of;
use crate::verdict::{self, has, listed};

/// The packages that talk to a database server, of all languages, in lower case.
const DRIVERS: &str = "\
    pg pg-promise pg-native pg-pool pg-boss postgres postgresql @prisma/adapter-pg \
    @neondatabase/serverless @vercel/postgres @vercel/kv mysql mysql2 mariadb mssql tedious oracledb \
    mongoose mongodb ioredis redis @redis/client @upstash/redis bull bullmq connect-redis \
    connect-pg-simple @planetscale/database @libsql/client @supabase/supabase-js cassandra-driver \
    @clickhouse/client @elastic/elasticsearch @opensearch-project/opensearch neo4j-driver nano \
    psycopg psycopg2 psycopg2-binary psycopg-binary asyncpg aiopg pg8000 pymysql mysqlclient \
    mysql-connector-python aiomysql asyncmy pymongo motor mongoengine beanie aioredis hiredis \
    django-redis pyodbc pymssql cx-oracle elasticsearch opensearch-py clickhouse-driver \
    clickhouse-connect neo4j \
    github.com/lib/pq github.com/jackc/pgx github.com/go-pg/pg github.com/go-sql-driver/mysql \
    github.com/microsoft/go-mssqldb github.com/denisenkom/go-mssqldb github.com/redis/go-redis \
    github.com/go-redis/redis github.com/gomodule/redigo github.com/gocql/gocql \
    github.com/clickhouse/clickhouse-go github.com/elastic/go-elasticsearch \
    github.com/neo4j/neo4j-go-driver go.mongodb.org/mongo-driver gorm.io/driver/postgres \
    gorm.io/driver/mysql gorm.io/driver/sqlserver \
    tokio-postgres deadpool-postgres bb8-postgres r2d2_postgres mysql_async fred tiberius scylla \
    clickhouse \
    trilogy mongoid mongo activerecord-sqlserver-adapter activerecord-trilogy-adapter \
    predis/predis mongodb/mongodb ext-pgsql ext-pdo_pgsql ext-mysqli ext-pdo_mysql ext-mongodb \
    ext-redis \
    mysql-connector-java mysql-connector-j mariadb-java-client mssql-jdbc r2dbc-postgresql \
    r2dbc-mysql mongodb-driver-sync mongodb-driver-reactivestreams jedis lettuce-core \
    spring-boot-starter-data-mongodb spring-boot-starter-data-redis \
    npgsql npgsql.entityframeworkcore.postgresql mysqlconnector mysql.data \
    pomelo.entityframeworkcore.mysql microsoft.data.sqlclient system.data.sqlclient \
    microsoft.entityframeworkcore.sqlserver mongodb.driver stackexchange.redis \
    postgrex myxql tds redix mongodb_driver \
    @mikro-orm/postgresql @mikro-orm/mysql @mikro-orm/mariadb @mikro-orm/mongodb @mikro-orm/mssql \
    @payloadcms/db-postgres @payloadcms/db-vercel-postgres @payloadcms/db-mongodb slonik massive pgtyped \
    @databases/pg @databases/mysql @prisma/adapter-neon @prisma/adapter-planetscale @prisma/adapter-mssql \
    @prisma/adapter-mariadb postgres-pool pg-cursor pg-query-stream mysql-pool mongojs monk connect-mongo \
    @nestjs/mongoose @nestjs/bull @nestjs/bullmq @typegoose/typegoose agenda redis-om bee-queue \
    @keyv/postgres @keyv/mysql @keyv/mongo @keyv/redis @adonisjs/redis @auth/pg-adapter \
    @elastic/transport @clickhouse/client-web arangojs couchbase \
    psycopg-c psycopg-pool aioodbc aiomysql pymongo-async motor-asyncio redis-py-cluster rq \
    github.com/redis/rueidis github.com/jackc/pgconn github.com/uptrace/bun/driver/pgdriver \
    r2d2_redis deadpool-redis bb8-redis r2d2_mysql mysql_common redis-client sequel_pg \
    @aws-sdk/client-dynamodb @aws-sdk/lib-dynamodb dynamoose dynamodb-toolbox electrodb \
    @google-cloud/firestore @google-cloud/datastore @google-cloud/spanner @google-cloud/bigquery \
    @firebase/firestore firebase firebase-admin @azure/cosmos google-cloud-firestore google-cloud-datastore \
    google-cloud-spanner azure-cosmos pynamodb cloud.google.com/go/firestore cloud.google.com/go/datastore \
    cloud.google.com/go/spanner github.com/aws/aws-sdk-go-v2/service/dynamodb aws-sdk-dynamodb firestore \
    kreait/firebase-php google/cloud-firestore dynamoid \
    rethinkdb surrealdb snowflake-sdk aws-sdk supabase google-cloud-bigquery snowflake-connector-python \
    redshift-connector boto3 psycopg2cffi";

/// They also have the packages that others bring along: `@acme/orm` with its `pg`.
const LOCKS: &str = "\
    package-lock.json npm-shrinkwrap.json pnpm-lock.yaml yarn.lock bun.lock bun.lockb poetry.lock uv.lock \
    pdm.lock pipfile.lock gemfile.lock go.sum cargo.lock composer.lock";

/// Libraries for several kinds of databases, whose driver is a word next to them: a feature of
/// `sqlx`, the `provider` of Prisma.
const FOR_MANY: &str = "sqlx diesel diesel-async sea-orm sea-orm-migration";
const SERVERS: &str =
    "postgresql postgres pgsql mysql mariadb mongodb sqlserver sqlsrv mssql cockroachdb";

/// Files with dependencies or settings, by name. Also `compose.yml`, `.env.example` and the like.
pub(crate) fn is_a_source(name: &str) -> bool {
    const NAMES: &str = "\
        pyproject.toml pipfile setup.py setup.cfg environment.yml go.mod cargo.toml gemfile \
        composer.json pom.xml build.gradle build.gradle.kts libs.versions.toml mix.exs deno.json \
        deno.jsonc directory.packages.props database.yml";
    let name = name.to_ascii_lowercase();
    let ends = |ends: &[&str]| ends.iter().any(|e| name.ends_with(e));
    listed(NAMES, &name)
        || listed(LOCKS, &name)
        || is_compose(&name)
        || is_example(&name)
        || ends(&[".prisma", ".gemspec", ".csproj", ".fsproj"])
        || (name.starts_with("requirements") && ends(&[".txt", ".in"]))
}

fn is_compose(name: &str) -> bool {
    (name.starts_with("compose") || name.starts_with("docker-compose"))
        && (name.ends_with(".yml") || name.ends_with(".yaml"))
}

/// `.env.example`, `.env.test`, but not the person's own `.env`.
fn is_example(name: &str) -> bool {
    name.starts_with(".env")
        && has(
            name,
            "example sample template dist test testing ci defaults",
        )
}

/// What says that a database server may be used: `package.json: pg`. The first one found.
pub(crate) fn evidence(root: &Path) -> Option<String> {
    let walked = known::walked(root);
    let of_package = walked.packages.iter().find_map(|(folder, package)| {
        let driver = in_package_json(package)?;
        Some(format!(
            "{}: {driver}",
            known::file_in(folder, "package.json")
        ))
    });
    let mut files = walked.sources.iter();
    let found = of_package.or_else(|| {
        files.find_map(|file| {
            let name = file.rsplit('/').next().unwrap_or(file).to_ascii_lowercase();
            let text = match listed(LOCKS, &name) {
                // It can be bigger than anything else that is read.
                true => std::fs::read_to_string(root.join(file)).ok(),
                false => text_of(root, file),
            };
            // One that can't be read may have a driver in it.
            let Some(text) = text else {
                return Some(format!("{file}: preci can't read it"));
            };
            Some(format!("{file}: {}", in_file(file, &text)?))
        })
    });
    found.or_else(|| {
        let more = "the repo has more folders than preci looks through, or one that it can't open";
        (!walked.all).then(|| more.to_string())
    })
}

fn in_package_json(package: &Value) -> Option<String> {
    const LISTS: [&str; 4] = [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ];
    let lists = LISTS.iter().filter_map(|l| package.get(l)?.as_object());
    let mut names = lists.flat_map(|l| l.iter());
    let found = names.find(|(name, version)| {
        // `"db": "npm:pg@8"`
        let real = version.as_str().and_then(|v| v.strip_prefix("npm:"));
        let real = real.map(|v| v.rfind('@').filter(|i| *i > 0).map_or(v, |i| &v[..i]));
        listed(DRIVERS, name) || real.is_some_and(|r| listed(DRIVERS, r))
    });
    found.map(|(name, _)| name.clone())
}

/// Only the packages that the lock file really has. What another one could use, if it were there,
/// stands in many of these files, too.
fn in_lock(file: &str, text: &str) -> Option<String> {
    // Older ones have only names. In newer ones a name without the folder is one that could be used.
    let folders = text.contains("\"node_modules/");
    // These files have a hundred thousand lines.
    let drivers: HashSet<&str> = DRIVERS.split_whitespace().collect();
    let mut installed = !file.starts_with("pnpm");
    text.lines().find_map(|line| {
        let words = line.trim_start();
        let indent = line.len() - words.len();
        // Without the version: `@scope/pg@8.1.0`, `/pg@8.1.0(x)`, `/pg/8.1.0`
        let bare = |name: &str| {
            let name = name
                .trim_matches(['"', '\'', ' ', ','])
                .trim_start_matches('/');
            let end = name.char_indices().skip(1).find(|(_, c)| "@(".contains(*c));
            let name = end.map_or(name, |(i, _)| &name[..i]);
            let old = name
                .rsplit_once('/')
                .filter(|(_, v)| v.starts_with(|c: char| c.is_ascii_digit()));
            old.map_or(name, |(name, _)| name).to_ascii_lowercase()
        };
        let names: Vec<String> = match file {
            "package-lock.json" | "npm-shrinkwrap.json" => {
                let key = words.strip_suffix(": {").map(|k| k.trim_matches('"'));
                let key = key.filter(|k| !folders || k.contains("node_modules/"));
                let name = key.map(|k| k.rsplit("node_modules/").next().unwrap_or(k));
                name.map(bare).into_iter().collect()
            }
            "pnpm-lock.yaml" => {
                if indent == 0 && !words.is_empty() {
                    installed = words.starts_with("packages:") || words.starts_with("snapshots:");
                }
                let key = words.trim_end().trim_end_matches("{}").trim_end();
                let key = key.strip_suffix(':').filter(|_| installed && indent == 2);
                key.map(bare).into_iter().collect()
            }
            "yarn.lock" => {
                let key = words.strip_suffix(':').filter(|_| indent == 0);
                key.into_iter()
                    .flat_map(|k| k.split(", "))
                    .map(bare)
                    .collect()
            }
            // `"pg": ["pg@8.1.0", …`
            "bun.lock" => {
                let real = words.split_once(": [").map(|(_, list)| list);
                let real = real.and_then(|l| l.split(',').next());
                real.map(bare).into_iter().collect()
            }
            "pipfile.lock" => {
                let key = words.strip_suffix(": {").filter(|_| indent == 8);
                key.map(bare).into_iter().collect()
            }
            "gemfile.lock" => {
                let name = words.split(' ').next().filter(|_| indent == 4);
                name.map(bare).into_iter().collect()
            }
            "go.sum" => {
                let mut parts = words.split(' ');
                let (name, version) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                let main = name
                    .rsplit_once("/v")
                    .filter(|(_, n)| n.parse::<u8>().is_ok());
                let name = main.map_or(name, |(main, _)| main);
                let code = !version.ends_with("/go.mod");
                code.then(|| name.to_ascii_lowercase())
                    .into_iter()
                    .collect()
            }
            // `name = "pg"` and `"name": "a/pg"`
            _ => {
                let name = words
                    .strip_prefix("name = ")
                    .or(words.strip_prefix("\"name\": "));
                let name = name.map(|n| n.trim_matches(['"', ',', ' ']).to_ascii_lowercase());
                name.into_iter().collect()
            }
        };
        names.into_iter().find(|name| {
            drivers.contains(name.as_str()) || drivers.contains(name.replace('_', "-").as_str())
        })
    })
}

fn in_file(file: &str, text: &str) -> Option<String> {
    let name = file.rsplit('/').next().unwrap_or(file).to_ascii_lowercase();
    let comment =
        |l: &&str| l.starts_with(['#', ';']) || l.starts_with("//") || l.starts_with("<!--");
    if listed(LOCKS, &name) {
        return in_lock(&name, text);
    }
    let lines = || text.lines().map(str::trim).filter(|l| !comment(l));
    let shown = |line: &str| {
        crate::without_keys(line)
            .chars()
            .take(100)
            .collect::<String>()
    };
    if is_compose(&name) {
        let line = lines().find(|l| {
            let image = l.strip_prefix("image:");
            let service = l.strip_suffix(':').filter(|s| !s.contains(' '));
            image.or(service).is_some_and(verdict::names_a_store)
        });
        return line.map(shown);
    }
    if name.ends_with(".prisma") || is_example(&name) || name == "database.yml" {
        let line = lines().find(|l| {
            let server = |v: &str| has(v, SERVERS);
            let after = |key: &str| l.strip_prefix(key).is_some_and(server);
            after("provider")
                || after("adapter:")
                || after("DB_CONNECTION=")
                || l.split_once("://").is_some_and(|(before, _)| {
                    let kind = before.rsplit(['=', '"', '\'', ' ', '+']).next();
                    let kind = kind.unwrap_or("");
                    server(before) || listed("redis rediss amqp", kind)
                })
        });
        return line.map(shown);
    }
    // Names stand between quotes, brackets, signs for versions and the marks of XML.
    let apart = |c: char| c.is_whitespace() || "\"'`,;:=<>~^!()[]{}#|&".contains(c);
    let words = || {
        lines()
            .flat_map(|l| l.split(apart))
            .filter(|w| !w.is_empty())
    };
    let driver = |word: &&str| {
        let word = word.to_ascii_lowercase();
        let word = word.split('@').next().unwrap_or("");
        // `github.com/jackc/pgx/v5`
        let main = word
            .rsplit_once("/v")
            .filter(|(_, n)| n.parse::<u8>().is_ok());
        listed(DRIVERS, main.map_or(word, |(main, _)| main))
            || word.starts_with("ojdbc")
            // `psycopg2_binary` is the same package.
            || listed(DRIVERS, &word.replace('_', "-"))
    };
    let many = || {
        let library = words().find(|w| listed(FOR_MANY, w))?;
        let server = words().find(|w| has(w, SERVERS))?;
        Some(format!("{library} with {server}"))
    };
    words().find(driver).map(str::to_string).or_else(many)
}

/// Whether one of these calls, which [`known`] has all read, runs code of the project as a test.
/// What isn't listed here does.
pub(crate) fn may_test(calls: &[String]) -> bool {
    const OTHERS: [&str; 14] = [
        "tsgo",
        "oxfmt",
        "next lint",
        "deno check",
        "coverage report",
        "coverage xml",
        "coverage combine",
        "go build",
        "go mod",
        "cargo check",
        "cargo build",
        "cargo doc",
        "cargo fetch",
        "uv sync",
    ];
    calls.iter().any(|call| {
        let words: Vec<&str> = call.split_whitespace().collect();
        let installs = matches!(words[..], ["npm" | "pnpm" | "yarn" | "bun", first, ..]
            if first != "test");
        let other = OTHERS.iter().any(|o| {
            call.strip_prefix(o)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
        });
        !installs && call != "yarn" && !other && verdict::source_only(&words) != Some(true)
    })
}

#[cfg(test)]
mod tests {
    use super::{in_file, in_package_json, is_a_source, may_test};

    #[test]
    fn a_driver_for_a_server_is_found_in_every_language() {
        for (file, text) in [
            ("pyproject.toml", "dependencies = [\"psycopg[binary]>=3\"]"),
            ("pyproject.toml", "psycopg2_binary = \"^2\""),
            ("requirements-dev.txt", "PyMySQL==1.1"),
            ("go.mod", "require github.com/jackc/pgx/v5 v5.6.0"),
            (
                "Cargo.toml",
                "sqlx = { version = \"0.8\", features = [\"postgres\"] }",
            ),
            (
                "Cargo.toml",
                "[dependencies.diesel]\nfeatures = [\n  \"mysql\",\n]",
            ),
            ("Gemfile", "gem \"pg\", \"~> 1.1\""),
            ("composer.json", "{\"require\": {\"ext-pdo_mysql\": \"*\"}}"),
            ("pom.xml", "<artifactId>postgresql</artifactId>"),
            (
                "build.gradle.kts",
                "runtimeOnly(\"org.postgresql:postgresql:42.7\")",
            ),
            (
                "a/B.csproj",
                "<PackageReference Include=\"Npgsql\" Version=\"8\" />",
            ),
            ("mix.exs", "{:postgrex, \">= 0.0.0\"}"),
            ("prisma/schema.prisma", "  provider = \"postgresql\""),
            ("compose.yml", "services:\n  db:\n    image: postgres:16"),
            (".env.example", "DATABASE_URL=\"mysql://a:b@localhost/x\""),
            (".env.example", "DB_CONNECTION=pgsql"),
        ] {
            assert!(is_a_source(file.rsplit('/').next().unwrap()), "{file}");
            assert!(in_file(file, text).is_some(), "{file}: {text}");
        }
        for list in ["dependencies", "devDependencies"] {
            let package = serde_json::json!({ list: { "ioredis": "5" } });
            assert_eq!(in_package_json(&package).as_deref(), Some("ioredis"));
        }
        let package = serde_json::json!({ "dependencies": { "db": "npm:pg@8" } });
        assert!(in_package_json(&package).is_some());
    }

    #[test]
    fn a_file_or_a_library_for_several_kinds_is_no_server() {
        for (file, text) in [
            (
                "pyproject.toml",
                "dependencies = [\"sqlalchemy\", \"aiosqlite\"]",
            ),
            (
                "Cargo.toml",
                "sqlx = { version = \"0.8\", features = [\"sqlite\"] }",
            ),
            ("Gemfile", "gem \"sqlite3\"\n# gem \"pg\""),
            ("schema.prisma", "provider = \"sqlite\""),
            (
                ".env.example",
                "DATABASE_URL=file:./dev.db\nAPI=https://acme.com",
            ),
            ("compose.yml", "services:\n  web:\n    image: node:22"),
        ] {
            assert_eq!(in_file(file, text), None, "{file}: {text}");
        }
        assert!(!is_a_source(".env"));
    }

    #[test]
    fn what_is_not_listed_is_a_test() {
        let may = |call: &str| may_test(&[call.to_string()]);
        for call in [
            "node --test",
            "bun test",
            "jest",
            "go test ./...",
            "cargo test",
            "swift test",
        ] {
            assert!(may(call), "{call}");
        }
        for call in [
            "eslint .",
            "tsc --noEmit",
            "npm ci",
            "go vet ./...",
            "cargo clippy",
            "yarn",
        ] {
            assert!(!may(call), "{call}");
        }
        assert!(may_test(&["eslint .".to_string(), "jest".to_string()]));
    }
}
