//! The tools that may run unasked, each with its own options. A tool that writes files unless an
//! option forbids it has that option in `needs`. What is missing here is asked about, so a missing
//! option costs a question and nothing else. Never add one that repairs, writes or loads code.

use crate::verdict::listed;

/// Where a package manager finds the tool.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// No tool has this. It stands for all of them.
    Any,
    Js,
    Python,
    Ruby,
    Other,
}

/// What the words that are no options may be.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Rest {
    None,
    /// Files and folders that the tool only reads.
    Reads,
    /// Packages of Go in this folder.
    Go,
    /// Folders in which the tool looks for tests, or tests by name.
    Collects,
    /// Files that the tool runs, whatever is in them. Each has to be called a test.
    Loads,
}

pub(super) struct Tool {
    pub call: &'static str,
    pub kind: Kind,
    /// One of these has to be there.
    pub needs: &'static str,
    pub flags: &'static str,
    /// Options with a value: `--a b` or `--a=b`.
    pub valued: &'static str,
    pub rest: Rest,
    /// The same two for what stands behind `--`.
    pub after: &'static str,
    pub after_valued: &'static str,
}

const fn tool(
    kind: Kind,
    call: &'static str,
    needs: &'static str,
    flags: &'static str,
    valued: &'static str,
    rest: Rest,
) -> Tool {
    Tool {
        call,
        kind,
        needs,
        flags,
        valued,
        rest,
        after: "",
        after_valued: "",
    }
}

const fn cargo(call: &'static str, after: &'static str, after_valued: &'static str) -> Tool {
    Tool {
        after,
        after_valued,
        ..tool(Other, call, "", CARGO, CARGO_VALUED, Reads)
    }
}

use Kind::{Js, Other, Python, Ruby};
use Rest::{Collects, Go, Loads, None as Nothing, Reads};

const TSC: &str = "--pretty --skipLibCheck --incremental --strict --allowJs --checkJs -b --build --force --verbose";
const TSC_VALUED: &str = "-p --project --target --module --moduleResolution --jsx --lib --types";
const BIOME: &str = "--error-on-warnings --no-errors-on-unmatched --files-ignore-unknown=true --verbose --colors=off --colors=force";
const BIOME_VALUED: &str =
    "--reporter --diagnostic-level --max-diagnostics --config-path --log-level";
const VITEST: &str = "\
    --run --coverage --no-coverage --coverage=false --coverage.enabled --passWithNoTests --silent --globals \
    --no-file-parallelism --typecheck --dom --no-isolate --no-color --color --allowOnly=false --no-watch --watch=false";
const VITEST_VALUED: &str = "\
    --reporter --config -c --project --environment --maxWorkers --minWorkers --testTimeout --hookTimeout \
    --retry --bail --pool --shard -t --testNamePattern --dir --exclude --coverage.reporter --coverage.provider --logHeapUsage";
const JEST: &str = "\
    --ci --coverage --no-coverage --coverage=false --collectCoverage=false --passWithNoTests --silent --verbose \
    --runInBand -i --no-cache --colors --color --forceExit --detectOpenHandles --bail --logHeapUsage --all \
    --watchAll=false --watch=false --no-watchman --watchman=false --errorOnDeprecated --maxWorkers=50%";
const JEST_VALUED: &str = "\
    --config -c --maxWorkers -w --testPathPattern --testPathPatterns --testPathIgnorePatterns --testTimeout \
    --env --selectProjects --projects --coverageReporters --reporters --workerIdleMemoryLimit --shard -t \
    --testNamePattern --rootDir";
const NODE_TEST: &str =
    "--experimental-test-coverage --test-force-exit --test-only --enable-source-maps --no-warnings";
const NODE_TEST_VALUED: &str =
    "--test-reporter --test-concurrency --test-timeout --test-name-pattern --test-shard";
const RUFF: &str =
    "--no-fix --diff --preview --show-fixes --no-cache -q --quiet -n --isolated -v --verbose";
const RUFF_VALUED: &str = "\
    --output-format --config --select --ignore --extend-select --extend-ignore --target-version --exclude \
    --extend-exclude --line-length";
const CARGO: &str = "\
    --workspace --all --all-targets --all-features --no-default-features --locked --frozen --offline --release -r \
    --lib --bins --tests --examples --benches --doc --verbose -v -vv --quiet -q --no-fail-fast --keep-going \
    --no-deps --no-run --document-private-items";
const CARGO_VALUED: &str = "\
    -p --package --exclude --features -F --test --bin --example --bench --profile --cargo-profile --target --manifest-path \
    -j --jobs --message-format --color --partition --retries -P";
const LINTS: &str = "\
    -Dwarnings -Wwarnings -Dclippy::all -Wclippy::all -Dclippy::pedantic -Wclippy::pedantic";
const GO: &str =
    "-mod=vendor -mod=readonly -race -v -short -cover -failfast -shuffle=on -vet=off -trimpath";
const GO_VALUED: &str =
    "-count -timeout -coverprofile -covermode -run -parallel -p -tags -coverpkg -skip";
const FLUTTER: &str =
    "--no-fatal-infos --no-fatal-warnings --fatal-infos --fatal-warnings --no-pub --coverage";
const DENO: &str = "\
    -A --allow-all --allow-read --allow-write --allow-net --allow-env --allow-run --allow-sys --allow-ffi \
    --no-check --parallel --frozen --quiet -q --coverage --doc --all";

/// Options whose value can be a package or a file that the tool loads.
pub(super) const NAMED: &str = "\
    --reporter --reporters --coverageReporters --coverage.reporter --coverage.provider --coverage-reporter \
    --test-reporter -R -r --format -f --formatter --output-format --env --environment --pool --ui -u --parser";

/// The values that a tool brings itself, for those tools that take a module there: the tools, the
/// options, the names. For any other tool a plain word is enough.
pub(super) const OWN: &[(&str, &str, &str)] = &[
    (
        "jest react-scripts",
        "--reporters",
        "default summary github-actions agent",
    ),
    (
        "jest react-scripts vitest",
        "--coverageReporters --coverage.reporter",
        "clover cobertura html html-spa json json-summary lcov lcovonly none teamcity text text-lcov text-summary",
    ),
    (
        "c8 nyc",
        "--reporter -r",
        "clover cobertura html html-spa json json-summary lcov lcovonly none teamcity text text-lcov text-summary",
    ),
    ("jest", "--env", "node jsdom"),
    (
        "vitest",
        "--reporter",
        "default basic verbose dot json junit tap tap-flat hanging-process html github-actions blob tree agent",
    ),
    (
        "vitest",
        "--environment",
        "node jsdom happy-dom edge-runtime",
    ),
    ("vitest", "--pool", "threads forks vmThreads vmForks"),
    ("vitest", "--coverage.provider", "v8 istanbul"),
    (
        "mocha",
        "--reporter -R",
        "spec dot nyan tap landing list progress json json-stream html min doc markdown xunit",
    ),
    ("mocha", "--ui -u", "bdd tdd qunit exports"),
    (
        "eslint next xo",
        "--format -f --reporter",
        "stylish html json json-with-metadata",
    ),
    ("standard", "--parser --env", ""),
    ("node tsx", "--test-reporter", "spec tap dot junit lcov"),
    (
        "tap",
        "--reporter -R",
        "base terse min specy dot tap json junit markdown",
    ),
    (
        "knip",
        "--reporter",
        "symbols compact codeowners json codeclimate markdown disclosure github-actions",
    ),
    (
        "stylelint",
        "--formatter -f",
        "compact github json string tap unix verbose",
    ),
];

pub(super) const TOOLS: &[Tool] = &[
    // JavaScript and TypeScript
    tool(
        Js,
        "eslint",
        "",
        "--cache --no-cache --quiet --no-error-on-unmatched-pattern --no-warn-ignored \
         --report-unused-disable-directives --no-eslintrc --no-inline-config --color --no-color --pass-on-no-patterns",
        "--ext --max-warnings --format -f --config -c --cache-location --cache-strategy --ignore-path \
         --ignore-pattern --concurrency --report-unused-disable-directives-severity --flag",
        Reads,
    ),
    tool(
        Js,
        "prettier",
        "--check -c --list-different -l",
        "--cache --ignore-unknown -u --no-error-on-unmatched-pattern --no-config --no-color",
        "--log-level --loglevel --ignore-path --config --cache-location --cache-strategy",
        Reads,
    ),
    tool(Js, "tsc", "--noEmit", TSC, TSC_VALUED, Nothing),
    tool(Js, "tsgo", "--noEmit", TSC, TSC_VALUED, Nothing),
    tool(Js, "vue-tsc", "--noEmit", TSC, TSC_VALUED, Nothing),
    tool(
        Js,
        "svelte-check",
        "",
        "--fail-on-warnings --no-tsconfig",
        "--tsconfig --threshold --output --ignore",
        Nothing,
    ),
    tool(Js, "vitest", "", VITEST, VITEST_VALUED, Collects),
    tool(Js, "vitest run", "", VITEST, VITEST_VALUED, Collects),
    tool(Js, "jest", "", JEST, JEST_VALUED, Collects),
    tool(
        Js,
        "react-scripts test",
        "--watchAll=false",
        JEST,
        "",
        Collects,
    ),
    tool(
        Js,
        "mocha",
        "",
        "--exit --recursive --bail -b --parallel -p --forbid-only --forbid-pending --no-color --colors --color \
         --check-leaks --full-trace --allow-uncaught",
        "--timeout -t --reporter -R --extension --ui -u --jobs -j --grep -g --retries --slow --ignore --exclude --config",
        Loads,
    ),
    tool(
        Js,
        "ava",
        "",
        "--verbose -v --serial -s --tap --fail-fast --no-color",
        "--timeout -T --concurrency -c --match -m",
        Loads,
    ),
    tool(Js, "tape", "", "", "", Loads),
    tool(
        Js,
        "tap",
        "",
        "--disable-coverage --allow-incomplete-coverage --no-coverage",
        "--reporter -R --timeout -t --jobs -j",
        Loads,
    ),
    tool(
        Js,
        "bun test",
        "",
        "--coverage --bail --only",
        "--timeout --bail --coverage-reporter -t --test-name-pattern",
        Collects,
    ),
    tool(Js, "biome check", "", BIOME, BIOME_VALUED, Reads),
    tool(Js, "biome ci", "", BIOME, BIOME_VALUED, Reads),
    tool(Js, "biome lint", "", BIOME, BIOME_VALUED, Reads),
    tool(Js, "biome format", "", BIOME, BIOME_VALUED, Reads),
    tool(
        Js,
        "oxlint",
        "",
        "--deny-warnings --quiet --type-aware --type-check --import-plugin --react-plugin --jsx-a11y-plugin \
         --nextjs-plugin --vitest-plugin --jest-plugin --promise-plugin --node-plugin --disable-nested-config --no-ignore",
        "-c --config --max-warnings --format -f --tsconfig --ignore-path --ignore-pattern -D --deny -W --warn -A --allow --threads",
        Reads,
    ),
    tool(
        Js,
        "oxfmt",
        "--check --list-different",
        "",
        "-c --config --ignore-path",
        Reads,
    ),
    tool(
        Js,
        "stylelint",
        "",
        "--allow-empty-input --aei --cache --quiet -q --ignore-disables",
        "--max-warnings --config --ignore-path --formatter -f --cache-location",
        Reads,
    ),
    tool(
        Js,
        "xo",
        "",
        "--quiet --prettier --space",
        "--reporter --extension",
        Reads,
    ),
    tool(
        Js,
        "standard",
        "",
        "--verbose",
        "--ignore --env --global --parser",
        Reads,
    ),
    tool(
        Js,
        "next lint",
        "",
        "--quiet --no-cache --strict",
        "--max-warnings --dir -d --format -f",
        Nothing,
    ),
    tool(
        Js,
        "knip",
        "",
        "--production --strict --no-exit-code --cache --no-progress --include-entry-exports --no-config-hints --treat-config-hints-as-errors",
        "--include --exclude --workspace -W --reporter --max-issues --config -c --tsconfig -t",
        Nothing,
    ),
    tool(
        Js,
        "madge",
        "",
        "--circular -c --no-spinner --warning --no-color",
        "--extensions --ts-config --exclude -x",
        Reads,
    ),
    tool(Js, "cspell", "", CSPELL, CSPELL_VALUED, Reads),
    tool(Js, "cspell lint", "", CSPELL, CSPELL_VALUED, Reads),
    tool(
        Js,
        "markdownlint",
        "",
        "--dot --quiet -q",
        "--config -c --ignore -i --ignore-path -p --disable --enable",
        Reads,
    ),
    tool(Js, "markdownlint-cli2", "", "--no-globs", "--config", Reads),
    tool(Other, "node --test", "", NODE_TEST, NODE_TEST_VALUED, Loads),
    tool(Js, "tsx --test", "", NODE_TEST, NODE_TEST_VALUED, Loads),
    tool(
        Other,
        "deno test",
        "",
        DENO,
        "--config -c --filter --ignore --junit-path --reporter",
        Collects,
    ),
    tool(Other, "deno check", "", DENO, "--config -c", Reads),
    tool(
        Other,
        "deno lint",
        "",
        "--quiet -q --compact --json",
        "--config -c --ignore",
        Reads,
    ),
    tool(
        Other,
        "deno fmt",
        "--check",
        "--quiet -q",
        "--config -c --ignore --ext",
        Reads,
    ),
    // Python
    tool(
        Python,
        "pytest",
        "",
        "-v -vv -vvv -q -qq -s -x -l -ra -rA -rs -rf -rfE -rxXs --verbose --quiet --cov --cov-append --cov-branch \
         --no-cov --strict-markers --strict-config --strict --showlocals --disable-warnings --no-header --no-summary \
         --exitfirst --runxfail --benchmark-skip --benchmark-disable --doctest-modules --cache-clear",
        "--cov --cov-report --cov-config --cov-fail-under --tb --durations -n --numprocesses --maxfail -m -k --dist \
         --ignore --ignore-glob --deselect --color --timeout --junitxml --junit-xml -W --import-mode --rootdir \
         --asyncio-mode --reruns -c --capture --verbosity --log-level --log-cli-level",
        Collects,
    ),
    tool(
        Python,
        "unittest",
        "",
        "-v --verbose -b --buffer -f --failfast",
        "",
        Loads,
    ),
    tool(
        Python,
        "unittest discover",
        "",
        "-v --verbose -b --buffer -f --failfast",
        "-s --start-directory -p --pattern -t --top-level-directory",
        Loads,
    ),
    tool(
        Python,
        "mypy",
        "",
        "--strict --ignore-missing-imports --no-incremental --pretty --show-error-codes --show-error-context \
         --explicit-package-bases --namespace-packages --check-untyped-defs --no-error-summary --warn-unused-ignores \
         --warn-redundant-casts --disallow-untyped-defs --no-strict-optional --show-column-numbers --warn-unreachable",
        "--config-file --python-version --exclude -p --package -m --module --platform --follow-imports \
         --enable-error-code --disable-error-code --cache-dir",
        Reads,
    ),
    tool(Python, "pyright", "", PYRIGHT, PYRIGHT_VALUED, Reads),
    tool(Python, "basedpyright", "", PYRIGHT, PYRIGHT_VALUED, Reads),
    tool(Python, "ruff check", "", RUFF, RUFF_VALUED, Reads),
    tool(
        Python,
        "ruff format",
        "--check --diff",
        RUFF,
        RUFF_VALUED,
        Reads,
    ),
    tool(
        Python,
        "black",
        "--check --diff",
        "-q --quiet -v --verbose --color --no-color --preview -S --skip-string-normalization",
        "--config -l --line-length -t --target-version --exclude --extend-exclude --include --workers",
        Reads,
    ),
    tool(
        Python,
        "isort",
        "--check-only --check -c --diff",
        "-q --quiet -v --verbose --filter-files --color",
        "--profile --settings-path --sp --settings-file -l --line-length --skip --skip-glob --sg -p --project --src",
        Reads,
    ),
    tool(
        Python,
        "flake8",
        "",
        "--count --statistics --show-source -v --verbose -q",
        "--select --extend-select --ignore --extend-ignore --max-complexity --max-line-length --exclude --extend-exclude --config --format --per-file-ignores -j --jobs",
        Reads,
    ),
    tool(
        Python,
        "pylint",
        "",
        "-E --errors-only -v --verbose --recursive=y -rn -sn",
        "--rcfile --disable -d --enable -e -j --jobs --fail-under --fail-on --output-format -f --ignore --ignore-paths --max-line-length --score",
        Reads,
    ),
    tool(
        Python,
        "bandit",
        "",
        "-r --recursive -q --quiet -l -ll -lll -i -ii -iii",
        "-c --configfile -x --exclude --severity-level --confidence-level -s --skip -f --format",
        Reads,
    ),
    tool(
        Python,
        "yamllint",
        "",
        "-s --strict --no-warnings",
        "-c --config-file -f --format",
        Reads,
    ),
    tool(
        Python,
        "codespell",
        "",
        "-q -f --check-filenames --check-hidden",
        "--skip -S -I --ignore-words -L --ignore-words-list --config --toml",
        Reads,
    ),
    tool(
        Python,
        "coverage report",
        "",
        "-m --show-missing --skip-covered --skip-empty -i",
        "--fail-under --include --omit --rcfile --precision",
        Nothing,
    ),
    tool(
        Python,
        "coverage xml",
        "",
        "-i -q",
        "--rcfile --include --omit",
        Nothing,
    ),
    tool(
        Python,
        "coverage combine",
        "",
        "-q --keep",
        "--rcfile",
        Nothing,
    ),
    // Ruby and PHP
    tool(
        Ruby,
        "rspec",
        "",
        "--color --no-color --profile --fail-fast --order=random -fd -fp",
        "--format -f --tag -t --order --seed --exclude-pattern --pattern -P",
        Collects,
    ),
    tool(
        Ruby,
        "rubocop",
        "",
        "--parallel -P --display-cop-names -D --no-color --color --force-exclusion --no-server",
        "--format -f --config -c --fail-level --only --except",
        Reads,
    ),
    tool(
        Ruby,
        "standardrb",
        "",
        "--no-fix --parallel",
        "--format -f",
        Reads,
    ),
    tool(
        Ruby,
        "brakeman",
        "",
        "-q --quiet --no-pager -z --no-summary -A -w1 -w2 -w3 --exit-on-warn --no-progress --no-color",
        "--format -f -i --ignore-config",
        Nothing,
    ),
    tool(
        Ruby,
        "erblint",
        "",
        "--lint-all",
        "--format --config",
        Reads,
    ),
    tool(
        Other,
        "vendor/bin/phpunit",
        "",
        PHPUNIT,
        PHPUNIT_VALUED,
        Collects,
    ),
    tool(
        Other,
        "./vendor/bin/phpunit",
        "",
        PHPUNIT,
        PHPUNIT_VALUED,
        Collects,
    ),
    tool(
        Other,
        "vendor/bin/pest",
        "",
        PHPUNIT,
        PHPUNIT_VALUED,
        Collects,
    ),
    tool(
        Other,
        "./vendor/bin/pest",
        "",
        PHPUNIT,
        PHPUNIT_VALUED,
        Collects,
    ),
    tool(
        Other,
        "vendor/bin/phpstan analyse",
        "",
        PHPSTAN,
        PHPSTAN_VALUED,
        Reads,
    ),
    tool(
        Other,
        "./vendor/bin/phpstan analyse",
        "",
        PHPSTAN,
        PHPSTAN_VALUED,
        Reads,
    ),
    tool(
        Other,
        "vendor/bin/phpstan analyze",
        "",
        PHPSTAN,
        PHPSTAN_VALUED,
        Reads,
    ),
    tool(
        Other,
        "vendor/bin/phpstan",
        "",
        PHPSTAN,
        PHPSTAN_VALUED,
        Nothing,
    ),
    tool(
        Other,
        "vendor/bin/psalm",
        "",
        "--no-cache --no-progress --show-info=true --show-info=false --stats",
        "--threads --output-format --config -c",
        Reads,
    ),
    tool(
        Other,
        "vendor/bin/phpcs",
        "",
        "-p -s -n -q --colors",
        "--standard --extensions --ignore --report",
        Reads,
    ),
    tool(
        Other,
        "vendor/bin/pint",
        "--test",
        "-v",
        "--config --preset",
        Reads,
    ),
    tool(
        Other,
        "vendor/bin/php-cs-fixer fix",
        "--dry-run",
        "--diff -v -vv -vvv --ansi",
        "--config --show-progress --format",
        Reads,
    ),
    // Go
    tool(Other, "go test", "", GO, GO_VALUED, Go),
    tool(
        Other,
        "go vet",
        "",
        "-v -mod=vendor -mod=readonly",
        "-tags",
        Go,
    ),
    tool(
        Other,
        "go build ./...",
        "",
        "-v -race -trimpath -mod=vendor -mod=readonly",
        "-tags",
        Nothing,
    ),
    tool(Other, "go build -v ./...", "", "", "", Nothing),
    tool(Other, "go mod verify", "", "", "", Nothing),
    tool(Other, "gofmt", "-l -d", "-s -e", "", Reads),
    tool(Other, "gofumpt", "-l -d", "-e -extra", "", Reads),
    tool(
        Other,
        "golangci-lint run",
        "",
        "-v --verbose --fast --new --allow-parallel-runners --show-stats --issues-exit-code=1",
        "--timeout --config -c --out-format --build-tags -E --enable -D --disable --max-issues-per-linter --max-same-issues --concurrency -j --color",
        Go,
    ),
    tool(
        Other,
        "staticcheck",
        "",
        "-tests=false",
        "-checks -tags -f -go",
        Go,
    ),
    tool(Other, "govulncheck", "", "-test", "-tags -show", Go),
    // Rust
    cargo(
        "cargo test",
        "--nocapture --no-capture --quiet -q --show-output --test-threads=1",
        "--test-threads --skip --color --format",
    ),
    cargo("cargo nextest run", "", ""),
    cargo("cargo check", "", ""),
    cargo("cargo build", "", ""),
    cargo("cargo doc", "", ""),
    cargo("cargo clippy", LINTS, "-D -W -A -F"),
    Tool {
        after: "-l",
        after_valued: "--config --edition --color",
        ..tool(
            Other,
            "cargo fmt",
            "--check",
            "--all -v --verbose -q --quiet",
            "-p --package --manifest-path",
            Nothing,
        )
    },
    tool(
        Other,
        "cargo deny check",
        "",
        "--all-features --hide-inclusion-graph",
        "--config -D -W -A",
        Reads,
    ),
    tool(Other, "cargo machete", "", "--with-metadata", "", Reads),
    tool(
        Other,
        "rustfmt",
        "--check",
        "-v -q",
        "--edition --config-path --color",
        Reads,
    ),
    // Others
    tool(
        Other,
        "typos",
        "",
        "--hidden --force-exclude",
        "--config -c --exclude --format",
        Reads,
    ),
    tool(Other, "taplo fmt", "--check", "--diff", "--config", Reads),
    tool(
        Other,
        "taplo format",
        "--check",
        "--diff",
        "--config",
        Reads,
    ),
    tool(Other, "taplo lint", "", "", "--config", Reads),
    tool(
        Other,
        "actionlint",
        "",
        "-color -no-color -verbose",
        "-ignore -config-file -format -shellcheck=",
        Reads,
    ),
    tool(
        Other,
        "zizmor",
        "",
        "--offline --no-progress --pedantic -q",
        "--persona --min-severity --min-confidence --config -c --format",
        Reads,
    ),
    tool(
        Other,
        "shellcheck",
        "",
        "-x --external-sources -a --check-sourced",
        "-s --shell -e --exclude -S --severity -f --format -o --enable -P --source-path",
        Reads,
    ),
    tool(
        Other,
        "shfmt",
        "-d -l --diff --list",
        "-ci -sr -bn -s",
        "-i -ln",
        Reads,
    ),
    tool(
        Other,
        "hadolint",
        "",
        "--no-fail",
        "--config -c --ignore -t --failure-threshold -f --format",
        Reads,
    ),
    tool(
        Other,
        "dprint check",
        "",
        "--allow-no-files",
        "--config -c",
        Reads,
    ),
    tool(
        Other,
        "buf lint",
        "",
        "",
        "--error-format --path --exclude-path",
        Reads,
    ),
    tool(
        Other,
        "helm lint",
        "",
        "--strict --quiet --with-subcharts",
        "",
        Reads,
    ),
    tool(
        Other,
        "terraform fmt",
        "-check --check",
        "-recursive --recursive -diff --diff",
        "",
        Reads,
    ),
    tool(
        Other,
        "terraform validate",
        "",
        "-no-color -json",
        "",
        Nothing,
    ),
    tool(
        Other,
        "dart analyze",
        "",
        "--fatal-infos --fatal-warnings --no-fatal-warnings",
        "",
        Reads,
    ),
    tool(
        Other,
        "dart format",
        "--output=none",
        "--set-exit-if-changed",
        "-l --line-length",
        Reads,
    ),
    tool(
        Other,
        "dart test",
        "",
        "--coverage-only",
        "--reporter -r --concurrency -j --tags -t --exclude-tags -x --platform -p",
        Collects,
    ),
    tool(Other, "flutter analyze", "", FLUTTER, "", Reads),
    tool(
        Other,
        "flutter test",
        "",
        FLUTTER,
        "--reporter -r --concurrency -j --tags -t --exclude-tags -x",
        Collects,
    ),
    tool(
        Other,
        "swift test",
        "",
        "--parallel --enable-code-coverage -v",
        "--filter --skip -c --configuration",
        Nothing,
    ),
    tool(
        Other,
        "swiftlint",
        "",
        "--strict --quiet --no-cache",
        "--config --reporter",
        Reads,
    ),
    tool(
        Other,
        "swiftlint lint",
        "",
        "--strict --quiet --no-cache",
        "--config --reporter",
        Reads,
    ),
    tool(
        Other,
        "swiftformat",
        "--lint",
        "--quiet --strict",
        "--config --swiftversion",
        Reads,
    ),
    tool(Other, "dotnet test", "", DOTNET, DOTNET_VALUED, Reads),
    tool(
        Other,
        "dotnet format",
        "--verify-no-changes",
        "--no-restore",
        "--severity --verbosity -v",
        Reads,
    ),
];

const CSPELL: &str =
    "--no-progress --no-summary --quiet --gitignore --cache --dot --no-must-find-files";
const CSPELL_VALUED: &str = "--config -c --exclude -e --locale";
const PYRIGHT: &str = "--warnings --stats --verbose --outputjson --skipunannotated";
const PYRIGHT_VALUED: &str = "-p --project --pythonversion --pythonplatform --level";
const PHPUNIT: &str = "--testdox --no-coverage --stop-on-failure --colors=always --colors=never --parallel --display-warnings --display-deprecations --no-progress --ci";
const PHPUNIT_VALUED: &str = "--testsuite --filter --configuration -c --group --exclude-group --coverage-clover --log-junit --order-by --processes";
const PHPSTAN: &str = "--no-progress --ansi --no-ansi -v";
const PHPSTAN_VALUED: &str = "--memory-limit --level -l --configuration -c --error-format";
const DOTNET: &str = "--no-restore --no-build --nologo";
const DOTNET_VALUED: &str = "-c --configuration -v --verbosity --filter -f --framework --logger -l --collect --results-directory";

pub(super) const SETTINGS_OF_MANAGERS: [&str; 5] = [
    ".npmrc",
    "pnpm-workspace.yaml",
    ".yarnrc.yml",
    ".yarnrc",
    "bunfig.toml",
];

/// Whether each line of such a file is about something that starts no code. `script-shell` and
/// `node-options` are the ones that do.
pub(super) fn settings_are_known(file: &str, text: &str) -> bool {
    const KNOWN: &str = "\
        access allowbuilds allownonappliedpatches approvedgitrepositories audit audit-level auditlevel \
        autoinstallpeers autoinstallpeersfromhighestmatch blockexoticsubdeps catalog catalogmode catalogs \
        cleanupunusedcatalogs checksumbehavior compressionlevel dedupedirectdeps dedupeinjecteddeps \
        dedupepeerdependents defaultprotocol defaultsemverrangeprefix disallowworkspacecycles enableglobalcache \
        enablehardenedmode enableimmutableinstalls enableprepostscripts enablescripts enabletelemetry \
        enginestrict excludelinksfromlockfile extendnodepath fund gittagversion hoist hoistpattern \
        hoistworkspacepackages ignorecompatibilitydb ignoredbuiltdependencies ignoredoptionaldependencies \
        ignorescripts ignoreworkspacerootcheck includeworkspaceroot injectworkspacepackages legacypeerdeps \
        linkworkspacepackages lockfile logfilters loglevel managepackagemanagerversions maxsockets message \
        minimumreleaseage minimumreleaseageexclude minreleaseage networkconcurrency networktimeout nmhoistinglimits nmmode nodelinker \
        npmminimalagegate npmpreapprovedpackages onlybuiltdependencies overrides packageextensions packageimportmethod \
        packagelock packagemanagerstrict packagemanagerstrictversion packages patcheddependencies peerdependencyrules \
        preferfrozenlockfile preferoffline preferworkspacepackages progress provenance publichoistpattern \
        pnpmaddrootcheck recursiveinstall resolutionmode resolvepeersfromworkspaceroot saveexact saveprefix saveworkspaceprotocol \
        shamefullyhoist sharedworkspacelockfile shellemulator sideeffectscache strictdepbuilds strictpeerdependencies \
        strictpeers strictssl supportedarchitectures tagversionprefix trustpolicy trustpolicyexclude trustpolicyignoreafter \
        updatenotifier virtualstoredir virtualstoredirmaxlength workspaces yarnofflinemirror";
    const REGISTRIES: [&str; 3] = [
        "https://registry.npmjs.org",
        "https://registry.yarnpkg.com",
        "//registry.npmjs.org/",
    ];
    if file == "bunfig.toml" {
        // `[test] preload` and `[run] shell` start code.
        let known = |l: &str| {
            let name = l.split('=').next().unwrap_or(l).trim();
            l.starts_with(['#', '['])
                || listed(
                    "exact linker frozenLockfile saveTextLockfile peer optional dev auto coverage coverageThreshold coverageReporter timeout smol production minimumReleaseAge",
                    name,
                )
        };
        return text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .all(known);
    }
    let mut plugins = false;
    text.lines().all(|line| {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
            return true;
        }
        // Below a key of YAML. Only the plugins of yarn itself are known.
        if file.ends_with(".yaml") || file.ends_with(".yml") {
            if line.starts_with([' ', '-', '\t', '}', ']']) {
                let path = trimmed.trim_start_matches("- ").strip_prefix("path:");
                let own = |p: &str| {
                    p.trim()
                        .trim_matches('"')
                        .starts_with(".yarn/plugins/@yarnpkg/")
                };
                return !plugins
                    || path.map_or(
                        trimmed.starts_with("spec:")
                            || trimmed.starts_with("- checksum:")
                            || trimmed.starts_with("checksum:"),
                        own,
                    );
            }
            // All of it in one line, or in one more pair of brackets: `plugins: [./x.cjs]`.
            if trimmed.starts_with(['{', '"', '\''])
                || (trimmed.starts_with("plugins") && trimmed != "plugins:")
            {
                return false;
            }
            plugins = trimmed == "plugins:";
            if plugins {
                return true;
            }
        }
        let apart = if file == ".yarnrc" {
            ' '
        } else if file == ".npmrc" {
            '='
        } else {
            ':'
        };
        let (name, value) = trimmed.split_once(apart).unwrap_or((trimmed, ""));
        let (name, value) = (name.trim(), value.trim().trim_matches(['"', '\'']));
        let key: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let key = key.to_ascii_lowercase();
        let of_registry = key.ends_with("registry") || key == "npmregistryserver";
        (of_registry && REGISTRIES.iter().any(|r| value.starts_with(r)))
            || name.starts_with("//registry.npmjs.org/:")
            || (key == "yarnpath"
                && value
                    .trim_start_matches("./")
                    .starts_with(".yarn/releases/yarn-"))
            || listed(KNOWN, &key)
    })
}

/// They start another call and write down which lines it reached.
pub(super) const WRAPPERS: &[Tool] = &[
    tool(
        Js,
        "c8",
        "",
        "--all --check-coverage --per-file --100 --skip-full --exclude-after-remap",
        "--reporter -r --report-dir --reports-dir --lines --functions --branches --statements --include -n --exclude -x --src",
        Nothing,
    ),
    tool(
        Js,
        "nyc",
        "",
        "--all -a --check-coverage --per-file --silent -s --skip-full --cache --no-cache",
        "--reporter -r --report-dir --lines --functions --branches --statements --include -n --exclude -x --extension -e",
        Nothing,
    ),
];

pub(super) const COVERAGE_SETTINGS: [&str; 4] = [".nycrc", ".nycrc.json", ".c8rc", ".c8rc.json"];

/// The same settings in a form that preci doesn't read.
pub(super) const COVERAGE_IN_CODE: [&str; 12] = [
    ".nycrc.yml",
    ".nycrc.yaml",
    "nyc.config.js",
    "nyc.config.cjs",
    "nyc.config.mjs",
    ".c8rc.yml",
    ".c8rc.yaml",
    ".c8rc.js",
    ".c8rc.cjs",
    ".c8rc.mjs",
    "c8.config.js",
    "c8.config.cjs",
];

/// Builds that write nothing but their output. preci never starts one unasked. When a person did and
/// the memory ran out, it may start again.
pub(super) const BUILDS: &[Tool] = &[
    tool(Js, "tsc", "", TSC, TSC_VALUED, Nothing),
    tool(Js, "vue-tsc", "", TSC, TSC_VALUED, Nothing),
    tool(
        Js,
        "vite build",
        "",
        "--sourcemap --emptyOutDir",
        "--mode -m --config -c --logLevel -l",
        Nothing,
    ),
    tool(
        Js,
        "webpack",
        "",
        "--watch=false --no-watch --progress --color --no-color",
        "--mode --config -c",
        Nothing,
    ),
    tool(Js, "rollup", "-c --config", "--silent", "", Nothing),
    tool(Js, "next build", "", "--turbopack --no-lint", "", Nothing),
    tool(Other, "dotnet build", "", DOTNET, DOTNET_VALUED, Reads),
];
