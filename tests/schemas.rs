//! Replays validation cases recorded from the zod schemas of the TypeScript server (1.5.2): same
//! verdicts, same parsed values, same issue texts. `SCHEMA_CORPUS` points at a larger recording.
use serde_json::Value;
use std::collections::BTreeMap;
use tronsave_mcp::schema::{Schema, describe};
use tronsave_mcp::{catalog::Catalog, js, mcp, oauth};

fn check(schema: &Schema, case: &Value) -> Result<(), String> {
    match (schema.parse(Some(case["v"].clone())), case.get("e"), case.get("o")) {
        (Ok(got), None, Some(want)) if js::stringify(&got) == js::stringify(want) => Ok(()),
        (Err(got), Some(want), None) => {
            let got = describe(got);
            if want == &got { Ok(()) } else { Err(format!("issues\n  want {want}\n  got  {got:?}")) }
        }
        (Ok(got), _, _) => Err(format!("accepted as {got}, want {}", case)),
        (Err(got), _, _) => Err(format!("rejected: {}", describe(got))),
    }
}

#[test]
fn matches_recorded_validation() {
    let catalog = Catalog::load();
    let path = std::env::var("SCHEMA_CORPUS").unwrap_or_else(|_| "tests/fixtures/schemas.jsonl".into());
    let corpus = std::fs::read_to_string(&path).expect("corpus");
    let (mut failures, mut total) = (BTreeMap::<String, (usize, String)>::new(), 0);
    for line in corpus.lines() {
        total += 1;
        let case: Value = serde_json::from_str(line).expect("case");
        let name = case["s"].as_str().expect("schema name");
        let flag = |got: bool| if case["b"] == got { Ok(()) } else { Err(format!("got {got}")) };
        let outcome = match name.split_once(':') {
            Some(("in", tool)) => check(&catalog.get(tool).expect("tool").input, &case),
            Some(("out", tool)) => check(&catalog.get(tool).expect("tool").output, &case),
            _ if name == "client" => check(&oauth::handlers::CLIENT_METADATA, &case),
            _ if name == "init" => flag(mcp::is_initialize(&case["v"])),
            _ => flag(mcp::classify(&case["v"]).is_some()),
        };
        if let Err(problem) = outcome {
            let entry = failures.entry(name.to_owned()).or_insert_with(|| (0, format!("{}\n  {problem}", case["v"])));
            entry.0 += 1;
        }
    }
    let shown: Vec<_> = failures.iter().take(12).map(|(n, (c, first))| format!("{n} ×{c}: {first}")).collect();
    assert!(
        failures.is_empty() && total > 0,
        "{} of {total} cases differ\n{}",
        failures.values().map(|f| f.0).sum::<usize>(),
        shown.join("\n")
    );
}
