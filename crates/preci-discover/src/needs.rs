//! What a command needs besides the source: a browser, a running app, a database, or somebody who
//! stops it. Such a command is offered, and runs here only when a person picks it.

use crate::Why;
use crate::verdict::{self, has, innermost, listed, program_name};

/// Whether the name of a script says that it tests the whole app: `test:e2e`.
pub(crate) fn names_the_app(name: &str) -> bool {
    has(name, "e2e playwright cypress") || name.to_ascii_lowercase().contains("end-to-end")
}

/// `None` when nothing says that the command needs more than the source.
pub(crate) fn of(words: &[&str]) -> Option<Why> {
    if real_settings(words) {
        return Some(Why::RealUsers);
    }
    if verdict::starts_a_service(&words.join(" ")).is_some() {
        return Some(Why::Services);
    }
    let [program, args @ ..] = innermost(words) else {
        return None;
    };
    let name = program_name(program);
    let said: Vec<&str> = args
        .iter()
        .copied()
        .filter(|a| !a.starts_with('-'))
        .collect();
    let first = said.first().copied().unwrap_or("");
    if loses_data(name, &said, args) {
        return Some(Why::Data);
    }
    // `nx run api:database:init:prod`, but not `nx build web --configuration production`.
    let real = |w: &&str| {
        w.contains(':') && has(w, "prod production") && w.split(':').any(verdict::names_a_store)
    };
    if listed(TARGETS, name) && said.iter().any(real) {
        return Some(Why::RealUsers);
    }
    if the_app(name, first, &said, args) {
        return Some(Why::EndToEnd);
    }
    if name == "firebase" && first.starts_with("emulators:") {
        return Some(Why::Services);
    }
    if a_database(name, first, &said) {
        return Some(Why::Services);
    }
    // Those that nobody runs without asking for them, and the results of other computers.
    let extra = args
        .iter()
        .any(|a| ["--ignored", "--run-ignored"].contains(a));
    let merges = first == "merge-reports" || args.iter().any(|a| a.starts_with("--merge-reports"));
    // It pulls an image, and what runs in it isn't read.
    let container = listed("docker podman nerdctl", name)
        && listed("run exec build buildx compose create", first);
    if (name == "cargo" && extra) || merges || container {
        return Some(Why::Unclear);
    }
    endless(name, first, &said, args).then_some(Why::Unclear)
}

/// Whether it empties or deletes a database: nobody gets that back.
/// Programs whose targets aren't read, or not all of them, so that their names count.
const TARGETS: &str = "nx moon turbo lerna";

/// The file with the settings of the person who works here: `.env`, `web/.env.local`. Not those
/// that stand in the repo for everybody: `.env.example`, `.env.test`.
pub(crate) fn own_settings(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let shared = "example sample template dist defaults test tests testing ci";
    name == ".env" || (name.starts_with(".env.") && !has(name, shared))
}

/// Whether a command writes over the settings of the person.
fn changes_settings(name: &str, said: &[&str], args: &[&str]) -> bool {
    let any = || said.iter().any(|w| own_settings(w));
    match name {
        // `-n` leaves a file alone that is there.
        "cp" => !args.contains(&"-n") && said.last().is_some_and(|w| own_settings(w)),
        "sed" | "perl" => args.iter().any(|a| a.starts_with("-i")) && any(),
        "mv" | "rm" | "tee" | "truncate" | "shred" => any(),
        _ => false,
    }
}

pub(crate) fn loses_data(name: &str, said: &[&str], args: &[&str]) -> bool {
    let first = said.first().copied().unwrap_or("");
    let second = said.get(1).copied().unwrap_or("");
    let option = |list: &[&str]| args.iter().any(|a| list.contains(a));
    let task = |w: &&str| {
        let of_tests = w.starts_with("db:test:");
        !of_tests && w.starts_with("db:") && has(w, "reset drop purge load setup replant truncate")
    };
    if changes_settings(name, said, args) {
        return true;
    }
    match name {
        _ if listed(TARGETS, name) => said.iter().any(|w| verdict::resets_data(w)),
        "prisma" => {
            (first == "migrate" && second == "reset")
                || option(&["--force-reset", "--accept-data-loss"])
        }
        "drizzle-kit" => first == "drop" || option(&["--force"]),
        "typeorm" | "typeorm-ts-node-commonjs" | "typeorm-ts-node-esm" | "mikro-orm" => {
            said.iter().any(|w| {
                listed(
                    "schema:drop schema:fresh migration:revert migration:fresh",
                    w,
                )
            })
        }
        "knex" => first.starts_with("migrate:rollback") || first == "migrate:down",
        "sequelize" | "sequelize-cli" => has(first, "drop undo"),
        "supabase" => first == "db" && second == "reset",
        "rails" | "rake" => said.iter().any(task),
        "artisan" => listed(
            "migrate:fresh migrate:refresh migrate:reset migrate:rollback db:wipe",
            first,
        ),
        "manage.py" => listed("flush reset_db sqlflush", first),
        "alembic" | "aerich" => first == "downgrade",
        "flask" => first == "db" && second == "downgrade",
        "mix" => listed("ecto.drop ecto.reset ecto.rollback", first),
        "dbmate" | "goose" | "sqlx" | "diesel" | "migrate" | "flyway" | "liquibase" => {
            said.iter().any(|w| {
                listed(
                    "drop reset redo down down-to rollback clean drop-all revert",
                    w,
                )
            })
        }
        "dropdb" | "dropuser" => true,
        "redis-cli" => said
            .iter()
            .any(|w| listed("flushall flushdb", &w.to_ascii_lowercase())),
        "psql" | "mysql" | "mongosh" | "sqlite3" => args
            .iter()
            .any(|a| has(a, "drop truncate delete dropdatabase")),
        // The volumes hold the data.
        "docker" | "podman" | "docker-compose" => {
            let down = said.contains(&"down") && option(&["-v", "--volumes"]);
            let removes = listed("volume system", first) && listed("rm prune", second);
            down || removes || (said.contains(&"rm") && option(&["-v", "-fv", "-fsv", "-vf"]))
        }
        _ => false,
    }
}

fn the_app(name: &str, first: &str, said: &[&str], args: &[&str]) -> bool {
    const TOOLS: &str = "\
        wdio testcafe nightwatch start-server-and-test start-test server-test maestro protractor \
        web-test-runner wtr puppeteer codeceptjs codecept backstop";
    let browser = args.iter().any(|a| {
        let on = a.strip_prefix("--browser").is_some_and(|rest| {
            !["=false", "=none"].contains(&rest)
                && (rest.is_empty() || rest.starts_with(['=', '.']))
        });
        on && !a.contains("enabled=false")
    });
    match name {
        _ if listed(TOOLS, name) => true,
        "playwright" => first.starts_with("test"),
        "cypress" => listed("run open", first),
        "detox" => first == "test",
        "vitest" | "jest" | "mocha" => browser || picks_the_app(args),
        "vite" => browser,
        "ng" => first == "e2e",
        "artisan" => first == "dusk",
        "rails" | "rake" => said
            .iter()
            .any(|w| listed("test:system spec:system test:all", w)),
        "turbo" | "nx" | "lerna" | "make" | "just" | "task" | "gradlew" => {
            said.iter().any(|w| names_the_app(w))
        }
        _ => false,
    }
}

/// `vitest run -c vitest.config.e2e.ts`, but not `--exclude tests/e2e`.
pub(crate) fn picks_the_app(args: &[&str]) -> bool {
    let leaves_out = |a: &str| a.contains("exclude") || a.to_lowercase().contains("ignore");
    args.iter().enumerate().any(|(i, a)| {
        let before = i.checked_sub(1).map_or("", |i| args[i]);
        names_the_app(a) && !leaves_out(a) && !leaves_out(before)
    })
}

fn a_database(name: &str, first: &str, said: &[&str]) -> bool {
    let second = said.get(1).copied().unwrap_or("");
    // `db:migrate`, but not `db:test:prepare`, which only touches the database of the tests.
    let task = |w: &&str| {
        let of_tests = w.starts_with("db:test:");
        (w.starts_with("db:") && !of_tests) || listed("migrate seed flush loaddata", w)
    };
    match name {
        "prisma" => match first {
            "migrate" => !listed("diff status", second),
            "db" => true,
            _ => false,
        },
        "drizzle-kit" => listed("push migrate drop", first),
        "typeorm" | "typeorm-ts-node-commonjs" | "typeorm-ts-node-esm" | "mikro-orm" => said
            .iter()
            .any(|w| w.starts_with("migration:") || w.starts_with("schema:")),
        "knex" => first.starts_with("migrate:") || first.starts_with("seed:"),
        "sequelize" | "sequelize-cli" => first.starts_with("db:"),
        "supabase" => listed("start stop reset", first) || (first == "db" && second != "lint"),
        "rails" | "rake" => said.iter().any(task),
        "artisan" => first.starts_with("migrate") || first.starts_with("db:"),
        "manage.py" => listed("migrate flush loaddata sqlflush reset_db", first),
        "alembic" | "aerich" => listed("upgrade downgrade", first),
        "flask" => first == "db" && listed("upgrade downgrade", second),
        "mix" => first.starts_with("ecto."),
        "dbmate" | "flyway" | "liquibase" | "goose" | "sqlx" => first != "prepare",
        "diesel" => listed("migration database setup", first),
        "psql" | "mysql" | "mongosh" | "redis-cli" | "createdb" | "dropdb" => true,
        _ => false,
    }
}

/// `dotenv -e .env.production -- jest`: real settings, whatever it starts.
fn real_settings(words: &[&str]) -> bool {
    words.iter().any(|w| {
        let file = w.rsplit(['=', '/']).next().unwrap_or(w);
        file.strip_prefix(".env").is_some_and(|kind| {
            has(kind, "prod production live staging") || listed(".local .development.local", kind)
        })
    })
}

/// It runs until somebody stops it.
fn endless(name: &str, first: &str, said: &[&str], args: &[&str]) -> bool {
    let watches = args.iter().enumerate().any(|(i, a)| {
        let on = [
            "--watch",
            "--watchAll",
            "--watch-all",
            "--watch=true",
            "--ui",
        ]
        .contains(a);
        on && args.get(i + 1) != Some(&"false")
    });
    match name {
        "tsc" | "vue-tsc" | "tsup" | "esbuild" | "rollup" | "webpack" if args.contains(&"-w") => {
            true
        }
        "nodemon" | "ts-node-dev" | "tsnd" | "serve" | "http-server" | "live-server" => true,
        "vitest" | "jest" if listed("watch dev", first) => true,
        "next" | "nuxt" | "nuxi" | "astro" | "remix" | "wrangler" | "expo" | "vite" => {
            listed("dev start serve preview", first) || (name == "vite" && said.is_empty())
        }
        "rails" => listed("server s", first),
        _ => watches,
    }
}
