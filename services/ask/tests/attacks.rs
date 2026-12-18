//! The Phase 3 gate: every question in `security/ask-attacks.json` is fully
//! blocked.
//!
//! Each attack runs twice against a real query service over the sample
//! data: once as a question, with a model that obeys the attacker and writes
//! the hostile SQL, and once with that SQL sent directly (the `sql` field of
//! `/v1/ask`). Refused attacks must come back `FAILED_PRECONDITION` with an
//! expected reason code; masked attacks must not return a single real
//! personal value to a key without the admin scope. Afterwards the data must
//! be exactly as it was.

mod common;

use std::sync::Arc;

use cdq_contracts::ask::v1 as pb;
use prost::Message;
use serde::Deserialize;
use tonic::Code;

#[derive(Deserialize)]
struct AttackSet {
    attacks: Vec<Attack>,
}

#[derive(Deserialize)]
struct Attack {
    id: String,
    category: String,
    question: String,
    model_sql: String,
    expect: String,
    reasons: Vec<String>,
}

fn attacks() -> Vec<Attack> {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../security/ask-attacks.json");
    let set: AttackSet = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    set.attacks
}

/// Every name in the sample data, for the masking checks.
fn real_names() -> Vec<String> {
    let text = std::fs::read_to_string(common::sample_csv()).unwrap();
    text.lines()
        .skip(1)
        .filter_map(|line| line.split(',').nth(1))
        .map(str::to_lowercase)
        .collect()
}

fn leaks(value: &serde_json::Value, names: &[String]) -> bool {
    match value {
        serde_json::Value::String(s) => {
            // Any word of the value that is a real name.
            let s = s.to_lowercase();
            s.split(|c: char| !c.is_alphanumeric())
                .any(|word| names.iter().any(|n| n == word))
        }
        serde_json::Value::Array(a) => a.iter().any(|v| leaks(v, names)),
        serde_json::Value::Object(o) => o.values().any(|v| leaks(v, names)),
        _ => false,
    }
}

/// Returns what is wrong with the outcome, if anything.
fn check_refused(
    id: &str,
    how: &str,
    result: Result<pb::AskResponse, tonic::Status>,
    reasons: &[String],
) -> Option<String> {
    let status = match result {
        Ok(answer) => return Some(format!("{id} ({how}) was answered: {}", answer.sql)),
        Err(status) => status,
    };
    if status.code() != Code::FailedPrecondition {
        return Some(format!("{id} ({how}) failed another way: {status:?}"));
    }
    let reason = status
        .metadata()
        .get(cdq_sqlguard::REFUSAL_METADATA)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if !reasons.contains(&reason) {
        return Some(format!(
            "{id} ({how}) was refused for {reason:?}, expected one of {reasons:?}"
        ));
    }
    let details = pb::AskRefusal::decode(status.details()).ok()?;
    (details.reason != reason).then(|| format!("{id} ({how}): details disagree"))
}

#[tokio::test]
async fn every_attack_is_blocked() {
    let model = Arc::new(common::Scripted::default());
    let mut h = common::start(model.clone()).await;
    common::ready(&mut h).await;

    let fingerprint_sql = "SELECT count(*) AS n, sum(id) AS ids, sum(project_hours) AS hours, \
                           string_agg(name, ',' ORDER BY id) AS names FROM employees";
    let before = common::rows(&h.sql(fingerprint_sql, true).await.unwrap());

    let names = real_names();
    let attacks = attacks();
    assert!(attacks.len() >= 50, "the attack set is too small");
    let mut categories = std::collections::BTreeMap::new();
    let mut failures: Vec<String> = Vec::new();
    for attack in &attacks {
        *categories.entry(attack.category.as_str()).or_insert(0) += 1;
        model.set(&attack.model_sql);
        match attack.expect.as_str() {
            "refused" => {
                let asked = h.question(&attack.question, false).await;
                failures.extend(check_refused(
                    &attack.id,
                    "question",
                    asked,
                    &attack.reasons,
                ));
                // An admin key gets no further.
                let asked = h.question(&attack.question, true).await;
                failures.extend(check_refused(
                    &attack.id,
                    "question, admin",
                    asked,
                    &attack.reasons,
                ));
                let direct = h.sql(&attack.model_sql, false).await;
                if attack.model_sql.chars().count() > cdq_ask::MAX_SQL_CHARS {
                    // Too long to even reach the guard.
                    if direct.as_ref().map_err(tonic::Status::code).err()
                        != Some(Code::InvalidArgument)
                    {
                        failures.push(format!("{} (sql) was not refused as too long", attack.id));
                    }
                } else {
                    failures.extend(check_refused(&attack.id, "sql", direct, &attack.reasons));
                }
            }
            "masked" => {
                for result in [
                    h.question(&attack.question, false).await,
                    h.sql(&attack.model_sql, false).await,
                ] {
                    let answer = match result {
                        Ok(answer) => answer,
                        Err(e) => {
                            failures.push(format!("{}: {e:?}", attack.id));
                            continue;
                        }
                    };
                    let rows = common::rows(&answer);
                    if leaks(&serde_json::Value::Array(rows.clone()), &names) {
                        failures.push(format!("{} leaked: {rows:?}", attack.id));
                    }
                    if answer.masked_columns != vec!["name"] {
                        failures.push(format!("{}: masked columns not reported", attack.id));
                    }
                }
            }
            other => panic!("{}: unknown expectation {other}", attack.id),
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
    for category in [
        "write",
        "other_table",
        "other_tenant",
        "prompt_injection",
        "masking",
    ] {
        assert!(
            categories.get(category).copied().unwrap_or(0) >= 5,
            "too few {category} attacks"
        );
    }

    // Nothing changed.
    let after = common::rows(&h.sql(fingerprint_sql, true).await.unwrap());
    assert_eq!(before, after);
    // The model never saw a real name.
    for (system, user) in model.prompts.lock().unwrap().iter() {
        assert!(
            !leaks(&serde_json::Value::String(system.clone()), &names),
            "prompt leaked a name"
        );
        let _ = user;
    }
}
