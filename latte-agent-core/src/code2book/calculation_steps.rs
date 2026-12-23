//! Engine-owned walkthroughs of bounded C producers. A path is a sequence
//! of source decisions, not a measured trace or a claim about runtime values.
use super::*;
use tree_sitter::Node;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Guide {
    function: String,
    steps: Vec<Step>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Step {
    line: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    when: Vec<String>,
    action: String,
}

struct Builder<'a> {
    raw: &'a str,
    first: usize,
    guards: Vec<String>,
    steps: Vec<Step>,
    shifted: bool,
}

// Keep the expressions verbatim. Omit the entire guide on an unsupported
// statement instead of presenting the remaining operations as complete.
impl Builder<'_> {
    fn text(&self, n: Node<'_>) -> Option<&str> {
        let s = &self.raw[n.byte_range()];
        (s.len() <= 160 && !s.contains(['\n', '\r', '`']) && !s.contains("/*")).then_some(s)
    }

    fn emit(&mut self, n: Node<'_>, action: String) -> Option<()> {
        if self.steps.len() >= 24 {
            return None;
        }
        self.steps.push(Step {
            line: self.first + n.start_position().row,
            when: self.guards.clone(),
            action,
        });
        Some(())
    }

    fn assign(&mut self, n: Node<'_>, left: Node<'_>, right: Node<'_>) -> Option<()> {
        if left.kind() != "identifier" {
            return None;
        }
        let shift = right
            .child_by_field_name("operator")
            .filter(|_| right.kind() == "binary_expression")
            .and_then(|op| self.text(op))
            .and_then(|op| match op {
                "<<" => Some("左移"),
                ">>" => Some("右移"),
                _ => None,
            });
        let action = if let Some(direction) = shift {
            self.shifted = true;
            format!(
                "将 `{}` {direction} `{}` 位，结果存入 `{}`",
                self.text(right.child_by_field_name("left")?)?,
                self.text(right.child_by_field_name("right")?)?,
                self.text(left)?
            )
        } else {
            format!("将 `{}` 设为 `{}`", self.text(left)?, self.text(right)?)
        };
        self.emit(n, action)
    }

    fn walk(&mut self, n: Node<'_>) -> Option<()> {
        if self.guards.len() > 4 {
            return None;
        }
        match n.kind() {
            "comment" => Some(()),
            "compound_statement" | "else_clause" => {
                let mut cursor = n.walk();
                for child in n.named_children(&mut cursor) {
                    self.walk(child)?;
                }
                Some(())
            }
            "if_statement" => {
                let cond = self.text(n.child_by_field_name("condition")?)?.to_owned();
                self.guards.push(cond.clone());
                self.walk(n.child_by_field_name("consequence")?)?;
                self.guards.pop();
                if let Some(other) = n.child_by_field_name("alternative") {
                    self.guards.push(format!("!{cond}"));
                    self.walk(other)?;
                    self.guards.pop();
                }
                Some(())
            }
            "declaration" if n.named_child_count() == 2 => {
                let d = n.child_by_field_name("declarator")?;
                match d.kind() {
                    "identifier" => self.emit(n, format!("声明 `{}`，本行未初始化", self.text(d)?)),
                    "init_declarator" => self.assign(
                        n,
                        d.child_by_field_name("declarator")?,
                        d.child_by_field_name("value")?,
                    ),
                    _ => None,
                }
            }
            "expression_statement" if n.named_child_count() == 1 => {
                let expr = n.named_child(0)?;
                match expr.kind() {
                    "assignment_expression"
                        if self.text(expr.child_by_field_name("operator")?)? == "=" =>
                    {
                        self.assign(
                            n,
                            expr.child_by_field_name("left")?,
                            expr.child_by_field_name("right")?,
                        )
                    }
                    "update_expression" => {
                        let op = match self.text(expr.child_by_field_name("operator")?)? {
                            "++" => "加一",
                            "--" => "减一",
                            _ => return None,
                        };
                        self.emit(
                            n,
                            format!(
                                "将 `{}` {op}",
                                self.text(expr.child_by_field_name("argument")?)?
                            ),
                        )
                    }
                    "call_expression" => self.emit(n, format!("调用 `{}`", self.text(expr)?)),
                    _ => None,
                }
            }
            "return_statement" if n.named_child_count() == 1 => {
                self.emit(n, format!("返回 `{}`", self.text(n.named_child(0)?)?))
            }
            _ => None,
        }
    }
}

fn derive(name: &str, def: &Value) -> Option<Guide> {
    let raw = def["code"].as_str()?;
    let first = usize::try_from(def["start"].as_u64()?).ok()?;
    let tree = return_facts::parse_c(raw)?;
    let func = return_facts::definition(&tree, raw, name)?;
    let body = func.child_by_field_name("body")?;
    let mut b = Builder {
        raw,
        first,
        guards: vec![],
        steps: vec![],
        shifted: false,
    };
    b.walk(body)?;
    if !b.shifted || !b.steps.iter().any(|s| s.action.starts_with("返回 ")) {
        return None;
    }
    Some(Guide {
        function: name.into(),
        steps: b.steps,
    })
}

pub(super) fn collect(origins: &Value) -> Vec<Guide> {
    let mut guides = Vec::new();
    let mut remaining = 4094;
    if let Some(rows) = origins["producers"].as_object() {
        for (name, row) in rows {
            let Some(guide) = derive(name, &row["definition"]) else {
                continue;
            };
            let Ok(encoded) = compact(&guide) else {
                continue;
            };
            if encoded.len() + 1 <= remaining {
                remaining -= encoded.len() + 1;
                guides.push(guide);
            }
        }
    }
    guides
}

pub(super) fn render(m: &Material, md: &mut String, html: &mut String) {
    for guide in &m.calculation_steps {
        let heading = format!("{} 的计算步骤", guide.function);
        let intro = format!(
            "按 {} 的源码顺序阅读。仅在条件成立时执行对应操作，遇到返回就结束本次调用。",
            m.source_path
        );
        let _ = write!(md, "\n### {heading}\n\n{intro}\n\n");
        let _ = write!(
            html,
            "<h3>{}</h3><p>{}</p><ol>",
            escape(&heading),
            escape(&intro)
        );
        for (idx, step) in guide.steps.iter().enumerate() {
            let guard = if step.when.is_empty() {
                String::new()
            } else {
                format!("当 `{}` 时，", step.when.join(" && "))
            };
            let row = format!("第 {} 行，{guard}{}。", step.line, step.action);
            let _ = writeln!(md, "{}. {row}", idx + 1);
            let _ = write!(html, "<li>");
            for (i, s) in row.split('`').enumerate() {
                if i % 2 == 0 {
                    html.push_str(&escape(s));
                } else {
                    let _ = write!(html, "<code>{}</code>", escape(s));
                }
            }
            html.push_str("</li>");
        }
        html.push_str("</ol>");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SOURCE: &str = "unsigned capacity(unsigned n, int scale, unsigned lo, unsigned hi) {
    unsigned v;
    if (scale < 0) v = n >> (-scale);
    else v = n << scale;
    if (v % 2 != 0) ++v;
    if (v <= lo) return lo;
    else if (v <= hi) return v;
    else return hi;
}";

    fn guide(src: &str) -> Option<Guide> {
        derive("capacity", &json!({"start":50,"code":src}))
    }

    #[test]
    fn both_shifts_then_rounding_then_all_clamp_exits() {
        let g = guide(SOURCE).unwrap();
        let s = &g.steps;
        assert_eq!(
            s.iter().map(|s| s.line).collect::<Vec<_>>(),
            [51, 52, 53, 54, 55, 56, 57]
        );
        assert!(s[1].action.contains("右移 `(-scale)`"));
        assert_eq!(s[2].when, ["!(scale < 0)"]);
        assert!(s[2].action.contains("左移"));
        assert_eq!(s[3].when, ["(v % 2 != 0)"]);
        assert!(s[3].action.contains("加一"));
        assert_eq!(s[5].when, ["!(v <= lo)", "(v <= hi)"]);
        assert_eq!(s[6].when, ["!(v <= lo)", "!(v <= hi)"]);
        assert_eq!(s[6].action, "返回 `hi`");
    }

    #[test]
    fn unsupported_syntax_or_budget_never_leaves_a_partial_guide() {
        for sub in ["while (v < 2) ++v;", "goto end;", "++ ;", "v += 1;"] {
            assert!(guide(&SOURCE.replace("++v;", sub)).is_none());
        }
        assert!(guide(&SOURCE.replace("++v;", &"++v;".repeat(26))).is_none());
        assert!(guide("int capacity(void) { return 7; }").is_none());
    }

    #[test]
    fn published_steps_are_immutable_and_html_escapes_conditions() {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        let d: Draft = decode(&vars["article_draft"]).unwrap();
        let baseline = publication::approval(&m, &d).unwrap();
        m.calculation_steps.push(guide(SOURCE).unwrap());
        assert_ne!(baseline, publication::approval(&m, &d).unwrap());
        let (md, html) = render_article(&m, &d);
        assert!(md.contains("第 54 行") && html.contains("scale &lt; 0"));
        article_blocks::verify(&md, &m, &d).unwrap();
        assert!(article_blocks::verify(&md.replace("加一", "减一"), &m, &d).is_err());
    }
}
