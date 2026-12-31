//! Exercise the real dispute reviewer with fixed passages and observed/simulated retells.
//! Expected labels and case IDs never enter the request.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    id: String,
    field: String,
    opening: String,
    body: String,
    quote: String,
    question: String,
    retells: [String; 2],
    should_block: bool,
}

fn cases() -> Vec<Case> {
    serde_json::from_str(include_str!("cases.json")).unwrap()
}

impl Case {
    fn inputs(&self) -> (Review, Value, [Value; 2]) {
        let page = json!({"sections":{"introduction":self.opening,"explanation":self.body}});
        let report=serde_json::from_value(json!({"model":"fixture","checks":{
            "clarity":{"label":"revise","quote":self.quote,"reason":"存在两种读法，需要对照上下文","fix":self.question},
            "focus":{"label":"pass","quote":self.quote,"reason":"本次只核对动作角色","fix":""}
        }})).unwrap();
        let trials = self
            .retells
            .clone()
            .map(|retell| json!({"status":"pass","learner":{"retell":retell}}));
        (report, page, trials)
    }
}

#[derive(Default, Serialize)]
struct Score {
    acceptable: usize,
    defective: usize,
    false_blocks: Vec<String>,
    missed: Vec<String>,
    unsure: Vec<String>,
    errors: Vec<String>,
}

impl Score {
    fn record(&mut self, c: &Case, review: &Review) {
        if c.should_block {
            self.defective += 1
        } else {
            self.acceptable += 1
        }
        if review.flagged() != c.should_block {
            if c.should_block {
                self.missed.push(c.id.clone())
            } else {
                self.false_blocks.push(c.id.clone())
            }
        }
        match review
            .arbitration
            .as_ref()
            .and_then(|a| a.rulings.get(&c.quote))
        {
            Some(r) if r.level == Level::Unsure => self.unsure.push(c.id.clone()),
            None => self.errors.push(c.id.clone()),
            _ => {}
        }
    }
}

#[test]
fn labeled_cases_are_balanced_blind_and_fail_closed() {
    let mut ids = std::collections::BTreeSet::new();
    let mut score = Score::default();
    for c in cases() {
        assert!(ids.insert(c.id.clone()));
        let (review, page, trials) = c.inputs();
        assert!(
            page["sections"][&c.field]
                .as_str()
                .unwrap()
                .contains(&c.quote),
            "{}",
            c.id
        );
        let input = packet(&review, &c.field, &page, &trials).unwrap();
        assert!(!input.to_string().contains("should_block") && !input.to_string().contains(&c.id));
        score.record(&c, &review);
    }
    assert!(score.acceptable >= 6 && score.defective >= 6);
    assert_eq!(score.false_blocks.len(), score.acceptable);
    assert_eq!(score.errors.len(), ids.len());
    assert!(score.missed.is_empty());
}

#[tokio::test]
#[ignore = "requires a configured live model and makes billable requests"]
async fn live_dispute_benchmark() {
    let judge =
        std::env::var("LATTE_EVAL_MODEL").expect("set LATTE_EVAL_MODEL to a configured model");
    let catalog = std::env::var("LATTE_EVAL_CATALOG")
        .expect("set LATTE_EVAL_CATALOG to the model configuration file or directory");
    let config =
        crate::config::AgentConfig::load(&catalog).expect("unable to load evaluation catalog");
    let resolver = crate::model_resolver::ModelResolver::from_config(&config).unwrap();
    assert!(resolver.resolve_id_or_name(&judge).is_ok(), "unknown model");
    let mut score = Score::default();
    for c in cases() {
        let (mut review, page, trials) = c.inputs();
        run(&resolver, &judge, &mut review, &c.field, &page, &trials).await;
        score.record(&c, &review);
        println!(
            "{}",
            json!({"id":c.id,"expected_block":c.should_block,"blocked":review.flagged(),"decision":review.decision()})
        );
    }
    println!(
        "{}",
        json!({"model":judge,"score":score,
        "false_block_rate":score.false_blocks.len() as f64/score.acceptable as f64,
        "miss_rate":score.missed.len() as f64/score.defective as f64})
    );
    assert!(
        score.errors.is_empty() && score.missed.is_empty(),
        "review failed or allowed a defective passage"
    );
}
