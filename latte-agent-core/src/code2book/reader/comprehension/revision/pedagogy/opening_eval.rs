use super::*;

struct Case {
    question: &'static str,
    scene: &'static str,
    candidate: &'static str,
    on_topic: bool,
}

fn cases() -> Vec<Case> {
    let mut cases = vec![];
    for (question,scene,good,bad) in [
        ("它调用快路径时都传了哪些实参，最后又是怎么把结果交回来的？","以64字节为实参调用一次 je_malloc(64)","程序以64字节申请一次内存，入口把哪些实参交给快路径接手，入口又把谁的分配结果交回程序？","程序申请64字节内存时，入口传给快路径什么，又返回谁的结果，为什么64字节能提高缓存命中率？"),
        ("找不到键时返回什么？","在字典里查找名字小林","字典里没有小林，查找小林会返回什么？","查不到小林时返回什么，字典怎样选择扩容时机？"),
        ("入队后哪个元素先被取出？","队里有3人，小李排在最后","已有3人在排队，小李加入队尾后谁先出队？","已有3人排队，谁先出队，如何用两个栈实现队列？"),
        ("两次读取同一个文件时从哪里继续？","先读取8个字节","先读8个字节，再读一次会从哪里开始？","先读8个字节，再读一次从哪里开始，为什么每次读取8字节最快？"),
    ] {
        for (candidate,on_topic) in [(good,true),(bad,false)] {
            cases.push(Case{question,scene,candidate,on_topic});
        }
    }
    cases
}

fn input(c: &Case) -> (String, Value) {
    focus_input(
        &json!({"sections":{"example_input":c.scene,"example_result":"答案保密"}}),
        &json!({"field":"introduction","question":c.question,"candidate":c.candidate}),
        "",
    )
}

#[test]
fn only_opening_focus_sees_the_starting_scene() {
    for case in cases() {
        let (_, packet) = input(&case);
        assert_eq!(
            packet,
            json!({"field":"introduction","question":case.question,"candidate":case.candidate,"example_input":case.scene})
        );
    }
    let mut page = json!({"sections":{"example_input":"一次请求","example_result":"不要泄漏"}});
    let mut packet = json!({"field":"explanation","question":"问题","candidate":"原文"});
    assert_eq!(focus_input(&page, &packet, "职责").1, packet);
    packet["field"] = json!("introduction");
    assert_eq!(
        focus_input(&page, &packet, "").1["example_input"],
        "一次请求"
    );
    assert!(packet.get("example_input").is_none());
    for invalid in [
        Value::Null,
        json!("  "),
        json!("长".repeat(301)),
        json!({"answer":"答案"}),
    ] {
        page["sections"]["example_input"] = invalid;
        assert_eq!(focus_input(&page, &packet, "").1, packet);
    }
}

#[tokio::test]
#[ignore = "requires a configured live reader and makes billable requests"]
async fn live_opening_focus() {
    let catalog = std::env::var("LATTE_EVAL_CATALOG").unwrap();
    let model = std::env::var("LATTE_EVAL_MODEL").unwrap();
    let config = crate::config::AgentConfig::load(&catalog).unwrap();
    let resolver = crate::model_resolver::ModelResolver::from_config(&config).unwrap();
    let mut failures = 0;
    for c in cases() {
        let (prompt, packet) = input(&c);
        let result = checked_call(
            &resolver,
            &model,
            ("book_focus_review", "主线试读"),
            &prompt,
            &packet,
            |raw| focus(raw, c.candidate, true),
        )
        .await;
        let verdict = match result {
            Ok((decision, _)) => json!(decision.finding),
            Err(error) => json!({"error":error}),
        };
        let matched = verdict["label"] == if c.on_topic { "pass" } else { "revise" };
        println!(
            "{}",
            json!({"candidate":c.candidate,"expected_on_topic":c.on_topic,"verdict":verdict,"matched":matched})
        );
        failures += usize::from(!matched);
    }
    assert_eq!(failures, 0);
}
