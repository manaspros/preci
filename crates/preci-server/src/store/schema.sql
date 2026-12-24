-- One schema for SQLite and Postgres.
--
-- Rules that keep it valid on both:
--   * Types are TEXT and BIGINT only. Booleans are BIGINT 0 or 1, times are Unix seconds.
--   * {{id}} becomes each database's auto-numbered primary key.
--   * A commit column is `sha`, because COMMIT is a keyword.
--   * Every statement can run again on an existing database.
--
-- Secrets (tokens, codes, session cookies) are stored only as SHA-256, in *_hash columns.

CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- People who signed in through OIDC.
CREATE TABLE IF NOT EXISTS users (
    id {{id}},
    issuer TEXT NOT NULL,
    subject TEXT NOT NULL,
    email TEXT NOT NULL,
    name TEXT,
    admin BIGINT NOT NULL DEFAULT 0,
    created_at BIGINT NOT NULL,
    last_login_at BIGINT,
    UNIQUE (issuer, subject)
);

CREATE TABLE IF NOT EXISTS web_sessions (
    token_hash TEXT PRIMARY KEY,
    user_id BIGINT NOT NULL REFERENCES users (id),
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    -- Wrong device codes typed in this session.
    wrong_codes BIGINT NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS devices (
    id TEXT PRIMARY KEY,
    user_id BIGINT NOT NULL REFERENCES users (id),
    name TEXT NOT NULL,
    public_key TEXT NOT NULL UNIQUE,
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    last_seen_at BIGINT,
    -- Revoked for good by an admin.
    revoked_at BIGINT,
    -- Suspended after disagreeing with a spot check. While one device of a person is, none of theirs
    -- counts, also once this one is revoked. An admin's restore clears all of theirs.
    suspended_at BIGINT,
    suspended_reason TEXT
);

-- `kind` is 'session' for a CLI token and 'challenge' for the one-use value that a device signs to get one.
CREATE TABLE IF NOT EXISTS tokens (
    token_hash TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    device_id TEXT NOT NULL REFERENCES devices (id),
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    used_at BIGINT
);

-- Authorization codes of the browser (PKCE) login.
CREATE TABLE IF NOT EXISTS login_codes (
    code_hash TEXT PRIMARY KEY,
    user_id BIGINT NOT NULL REFERENCES users (id),
    device_name TEXT NOT NULL,
    public_key TEXT NOT NULL,
    code_challenge TEXT NOT NULL,
    redirect_uri TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    used_at BIGINT
);

-- The device-code login (RFC 8628). `status` is 'pending', 'approved' or 'denied'.
CREATE TABLE IF NOT EXISTS device_codes (
    device_code_hash TEXT PRIMARY KEY,
    user_code_hash TEXT NOT NULL UNIQUE,
    device_name TEXT NOT NULL,
    public_key TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    user_id BIGINT REFERENCES users (id),
    interval_seconds BIGINT NOT NULL,
    last_polled_at BIGINT,
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    used_at BIGINT
);

CREATE TABLE IF NOT EXISTS enroll_tokens (
    token_hash TEXT PRIMARY KEY,
    created_by BIGINT NOT NULL REFERENCES users (id),
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    used_at BIGINT,
    device_id TEXT REFERENCES devices (id)
);

CREATE TABLE IF NOT EXISTS bundle_keys (
    public_key TEXT PRIMARY KEY,
    added_by BIGINT REFERENCES users (id),
    created_at BIGINT NOT NULL,
    revoked_at BIGINT
);

CREATE TABLE IF NOT EXISTS bundles (
    version BIGINT PRIMARY KEY,
    envelope TEXT NOT NULL,
    public_key TEXT NOT NULL,
    source_commit TEXT NOT NULL,
    issued_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    published_at BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS nonces (
    nonce TEXT PRIMARY KEY,
    device_id TEXT NOT NULL REFERENCES devices (id),
    repo TEXT NOT NULL,
    sha TEXT NOT NULL,
    bundle_version BIGINT,
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    used_at BIGINT
);

-- Submissions that passed intake, including failed and modified runs.
CREATE TABLE IF NOT EXISTS attestations (
    id {{id}},
    repo TEXT NOT NULL,
    sha TEXT NOT NULL,
    device_id TEXT NOT NULL REFERENCES devices (id),
    nonce TEXT NOT NULL UNIQUE,
    bundle_version BIGINT NOT NULL,
    compliance TEXT NOT NULL,
    result TEXT NOT NULL,
    agent TEXT,
    envelope TEXT NOT NULL,
    digest TEXT NOT NULL,
    received_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS attestations_head ON attestations (repo, sha, id);
CREATE INDEX IF NOT EXISTS attestations_device ON attestations (device_id);

-- One row per PR head commit the server has looked at.
CREATE TABLE IF NOT EXISTS heads (
    repo TEXT NOT NULL,
    sha TEXT NOT NULL,
    pr BIGINT,
    branch TEXT,
    author TEXT,
    first_seen_at BIGINT NOT NULL,
    check_run_id BIGINT,
    -- The last posted decision, so that an unchanged one isn't posted again.
    decision TEXT,
    decision_detail TEXT,
    decided_at BIGINT,
    -- Null until a submission arrives, then 0 or 1 for good.
    spot_check BIGINT,
    closed_at BIGINT,
    PRIMARY KEY (repo, sha)
);

-- Commits that passed, with the newest commit of the default branch and the policy at that time. A
-- later change of either doesn't take the pass back.
CREATE TABLE IF NOT EXISTS passes (
    repo TEXT NOT NULL,
    sha TEXT NOT NULL,
    tip TEXT NOT NULL,
    bundle_version BIGINT NOT NULL,
    PRIMARY KEY (repo, sha)
);

-- Hosted workflow runs. The row is written before the dispatch call; `run_id` is filled in after it.
CREATE TABLE IF NOT EXISTS hosted_runs (
    id {{id}},
    -- Names what is dispatched, so that two evaluations at once dispatch it once.
    dispatch_key TEXT NOT NULL UNIQUE,
    repo TEXT NOT NULL,
    sha TEXT NOT NULL,
    workflow TEXT NOT NULL,
    legs TEXT NOT NULL,
    why TEXT NOT NULL,
    run_id BIGINT,
    created_at BIGINT NOT NULL,
    finished_at BIGINT
);
CREATE INDEX IF NOT EXISTS hosted_runs_head ON hosted_runs (repo, sha);

-- A PR picked for a spot check. The pick stays, also for later commits, until one check finished.
CREATE TABLE IF NOT EXISTS spot_picks (
    repo TEXT NOT NULL,
    pr BIGINT NOT NULL,
    sha TEXT NOT NULL,
    picked_at BIGINT NOT NULL,
    done_at BIGINT,
    PRIMARY KEY (repo, pr)
);

-- What each result claimed about a picked commit: hosted jobs that it says pass, as JSON. Kept so
-- that a finished run can be compared after the PR moved on or was closed.
CREATE TABLE IF NOT EXISTS spot_claims (
    attestation BIGINT PRIMARY KEY REFERENCES attestations (id),
    repo TEXT NOT NULL,
    sha TEXT NOT NULL,
    device_id TEXT NOT NULL REFERENCES devices (id),
    legs TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS spot_claims_head ON spot_claims (repo, sha);

-- Commits of PRs for which a device sent a result that counted. A device with few is new.
CREATE TABLE IF NOT EXISTS trusted_results (
    device_id TEXT NOT NULL REFERENCES devices (id),
    repo TEXT NOT NULL,
    sha TEXT NOT NULL,
    PRIMARY KEY (device_id, repo, sha)
);

-- Starts of those runs that have no run id, or not yet. One that gets its id, or that GitHub refused,
-- is deleted. The others stay when their row in `hosted_runs` goes, so that the starts are limited.
-- `actors` is a JSON list: who started the runs that fit in everything else.
CREATE TABLE IF NOT EXISTS hosted_starts (
    id {{id}},
    repo TEXT NOT NULL,
    sha TEXT NOT NULL,
    workflow TEXT NOT NULL,
    actors TEXT NOT NULL DEFAULT '[]',
    created_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS hosted_starts_head ON hosted_starts (repo, sha, workflow);

-- Finished jobs of those runs. `leg` is the matrix value as JSON, or empty. Two forges can use the same
-- run id, and Bitbucket counts in each repo.
CREATE TABLE IF NOT EXISTS hosted_jobs (
    id {{id}},
    repo TEXT NOT NULL,
    sha TEXT NOT NULL,
    run_id BIGINT NOT NULL,
    job TEXT NOT NULL,
    leg TEXT NOT NULL DEFAULT '',
    conclusion TEXT NOT NULL,
    seconds BIGINT NOT NULL,
    finished_at BIGINT NOT NULL,
    UNIQUE (repo, run_id, job, leg)
);
CREATE INDEX IF NOT EXISTS hosted_jobs_recent ON hosted_jobs (repo, job, leg, finished_at);

-- Who applied an override label, and on which head. GitHub's API doesn't say this later.
CREATE TABLE IF NOT EXISTS overrides (
    repo TEXT NOT NULL,
    pr BIGINT NOT NULL,
    head_sha TEXT NOT NULL,
    login TEXT NOT NULL,
    label TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (repo, pr, head_sha, login, label)
);

CREATE TABLE IF NOT EXISTS fingerprints (
    repo TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    sha TEXT NOT NULL,
    device_id TEXT NOT NULL REFERENCES devices (id),
    passed BIGINT NOT NULL,
    seen_at BIGINT NOT NULL,
    PRIMARY KEY (repo, fingerprint, sha, device_id, passed)
);

-- One row per hosted job leg and PR head. `kind` is 'saved', 'ran' or 'shadow'.
CREATE TABLE IF NOT EXISTS savings (
    repo TEXT NOT NULL,
    sha TEXT NOT NULL,
    job TEXT NOT NULL,
    leg TEXT NOT NULL DEFAULT '',
    kind TEXT NOT NULL,
    minutes BIGINT NOT NULL,
    micro_usd BIGINT NOT NULL,
    -- 'shadow' only: did the local and hosted results agree?
    agreed BIGINT,
    recorded_at BIGINT NOT NULL,
    PRIMARY KEY (repo, sha, job, leg)
);

-- Webhook deliveries by X-GitHub-Delivery.
CREATE TABLE IF NOT EXISTS deliveries (
    id TEXT PRIMARY KEY,
    event TEXT NOT NULL,
    payload TEXT NOT NULL,
    received_at BIGINT NOT NULL,
    handled_at BIGINT
);

-- Background work. `state` is 'pending', 'running' or 'failed'; a finished job has no row.
CREATE TABLE IF NOT EXISTS jobs (
    id {{id}},
    job TEXT NOT NULL,
    state TEXT NOT NULL,
    not_before BIGINT NOT NULL,
    attempts BIGINT NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS jobs_one_pending ON jobs (job) WHERE state = 'pending';
CREATE INDEX IF NOT EXISTS jobs_due ON jobs (state, not_before);

-- Phase 3 adds tables only: the schema has no ALTER, so existing ones can't gain columns.

-- Devices that an admin made a build host. `repos` and `labels` are JSON lists of strings.
CREATE TABLE IF NOT EXISTS hosts (
    device_id TEXT PRIMARY KEY REFERENCES devices (id),
    repos TEXT NOT NULL,
    labels TEXT NOT NULL,
    added_by BIGINT NOT NULL REFERENCES users (id),
    created_at BIGINT NOT NULL,
    -- From the host's last claim, also when there was no job for it.
    os TEXT,
    arch TEXT,
    last_seen_at BIGINT
);

-- Checks that wait for a build host, or ran on one. There is no column for a command, on purpose:
-- a host takes those from the signed policy. `state` is 'queued', 'running', 'done', 'failed' or
-- 'cancelled'. `checks`, `labels` and `os` are JSON lists of strings.
CREATE TABLE IF NOT EXISTS host_jobs (
    id {{id}},
    repo TEXT NOT NULL,
    sha TEXT NOT NULL,
    checks TEXT NOT NULL,
    labels TEXT NOT NULL,
    os TEXT NOT NULL,
    asked_by TEXT NOT NULL REFERENCES devices (id),
    state TEXT NOT NULL DEFAULT 'queued',
    created_at BIGINT NOT NULL,
    queue_until BIGINT NOT NULL,
    -- Set by a claim, with a new nonce each time, so a host that lost its lease can't answer.
    host_id TEXT REFERENCES devices (id),
    nonce TEXT UNIQUE,
    claimed_at BIGINT,
    lease_until BIGINT,
    attempts BIGINT NOT NULL DEFAULT 0,
    -- The host's signed statement and its short report as JSON, or why there is none.
    -- The report is deleted 30 days after the job finished.
    envelope TEXT,
    report TEXT,
    error TEXT,
    finished_at BIGINT,
    -- The attestation that carried this result. It counts for that one only.
    used_by BIGINT REFERENCES attestations (id)
);
CREATE INDEX IF NOT EXISTS host_jobs_queue ON host_jobs (state, id);

-- One trial of one eval that uses the org model proxy. The run token is in `token_hash`.
CREATE TABLE IF NOT EXISTS llm_runs (
    id TEXT PRIMARY KEY,
    token_hash TEXT NOT NULL UNIQUE,
    device_id TEXT NOT NULL REFERENCES devices (id),
    repo TEXT NOT NULL,
    sha TEXT NOT NULL,
    check_name TEXT NOT NULL,
    trial BIGINT NOT NULL,
    -- The caps of this run. Null means no cap of that kind.
    max_tokens BIGINT,
    max_micro_usd BIGINT,
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS llm_runs_recent ON llm_runs (created_at);

-- One row per model call, written with the estimate before the call is sent and corrected after it,
-- so that a server that stops in between has counted it. All zero when the provider charged nothing.
-- Neither prompts nor answers are in it.
CREATE TABLE IF NOT EXISTS llm_receipts (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES llm_runs (id),
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    request_sha256 TEXT NOT NULL,
    input_tokens BIGINT NOT NULL,
    output_tokens BIGINT NOT NULL,
    -- Null when the model has no price.
    micro_usd BIGINT,
    cached BIGINT NOT NULL DEFAULT 0,
    created_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS llm_receipts_run ON llm_receipts (run_id);
CREATE INDEX IF NOT EXISTS llm_receipts_day ON llm_receipts (created_at);

-- Model answers, only while an org turned the cache on. `body` is base64.
CREATE TABLE IF NOT EXISTS llm_cache (
    cache_key TEXT PRIMARY KEY,
    content_type TEXT NOT NULL,
    body TEXT NOT NULL,
    input_tokens BIGINT NOT NULL,
    output_tokens BIGINT NOT NULL,
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS llm_cache_old ON llm_cache (expires_at);

-- People as the identity provider lists them through SCIM. A row stays after a person is removed.
CREATE TABLE IF NOT EXISTS scim_users (
    id TEXT PRIMARY KEY,
    user_name TEXT NOT NULL,
    -- `user_name` in lower case: SCIM compares it without case.
    user_name_key TEXT NOT NULL UNIQUE,
    external_id TEXT,
    -- The sign-in provider that was set up when `external_id` was saved, if there was one.
    issuer TEXT,
    email TEXT,
    name TEXT,
    active BIGINT NOT NULL,
    -- The account this person signed in with, once known.
    user_id BIGINT REFERENCES users (id),
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS scim_users_external ON scim_users (external_id);
CREATE INDEX IF NOT EXISTS scim_users_email ON scim_users (email);
