const LARGE_DIFF_LINES = 400;

const findings = [];
const files = turn.files ?? [];

const migrations = files.filter((f) => /(^|\/)migrations?\//.test(f.path));
if (migrations.length > 0) {
  findings.push({
    kind: "migration_changed",
    score: 0.8,
    evidence: migrations.slice(0, 20).map((f) => ({ path: f.path })),
    note: "a migration changed; check it can be rolled back",
  });
}

const changedLines = files.reduce((sum, f) => sum + f.added + f.removed, 0);
if (changedLines > LARGE_DIFF_LINES || turn.diff_truncated) {
  findings.push({
    kind: "large_diff",
    score: 0.5,
    evidence: [],
    note: `${changedLines} changed lines in ${files.length} files`,
  });
}

const rank = { quiet: 0, log: 1, check: 2, react: 3 };
const classes = findings.map((f) => (f.score >= 0.8 ? "react" : "check"));
const verdictClass = classes.reduce((a, b) => (rank[b] > rank[a] ? b : a), "quiet");

({ schema: "baton.verdict.v1", class: verdictClass, findings });
