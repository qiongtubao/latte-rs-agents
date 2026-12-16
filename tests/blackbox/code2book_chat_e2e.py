#!/usr/bin/env python3
"""Run the actual CLI Chat, and optionally the Web board, against a local model fixture."""

import argparse
import base64
import collections
import hashlib
from html import unescape
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

ROOT = Path(__file__).resolve().parents[2]
SOURCE_A = "latte-agent-ui-server/src/handlers.rs"
SOURCE_B = "latte-agent-ui-server/src/tasks.rs"
IMPORT_CALL = "import_todo_with_draft(&mut store"
TITLE = "从 Chat 到看板：读懂 Latte Agent 的一次任务执行"
LESSONS = (
    ("chat-entry", "receive-command", "Chat 如何收到一条工作流命令", "发送 /learn-plan 后，为什么 HTTP 202 不能用来判断工作流已经完成？", SOURCE_A, "chat_command", 9),
    ("board-import", "import-plan", "计划弹出来后，谁把它变成看板任务", "Chat 显示计划提案时，哪个请求才会把它交给任务导入逻辑？", SOURCE_A, "import_tasks", 9),
    ("dispatch-work", "index", "点一次父任务，为什么要先派发子任务", "一章已完成、一章待办时，为什么书任务走容器派发？", SOURCE_B, "is_container_with_pending_children", 7),
    ("handling-retries", "readme", "同一张卡片重做时，旧结果会写进去吗", "同一任务先运行甲后运行乙，甲晚回来时系统会怎么做？", SOURCE_B, "apply_workflow_finish", 18),
)
CHAPTERS = (
    ("输入命令", "在 Web Chat 区分命令受理与计划生成。"),
    ("确认计划", "对照浏览器请求和看板，确定任务卡何时创建。"),
    ("派发父子任务", "能根据子任务状态预测父任务走哪个派发分支。"),
    ("核对运行身份", "解释同一张卡片重做后，旧结果为什么不能收尾。"),
)


def git_source(path):
    return subprocess.check_output(["git", "show", f"HEAD:{path}"], cwd=ROOT, text=True).splitlines()


def source(path, symbol, size):
    lines = git_source(path)
    start = next(i for i, line in enumerate(lines, 1) if f"fn {symbol}(" in line)
    return dict(path=path, symbol=symbol, start=start, end=start + size - 1)


def import_implementation():
    lines = git_source(SOURCE_B)
    definition = source(SOURCE_B, "import_tasks", 1)["start"]
    end = next(i for i, line in enumerate(lines, 1) if i > definition and line == "}")
    call = next((i for i in range(definition + 1, end) if IMPORT_CALL in lines[i - 1]), None)
    assert call is not None, f"{SOURCE_B}: import_tasks no longer calls {IMPORT_CALL}"
    return dict(path=SOURCE_B, symbol="import_tasks", start=call, end=call + 2), dict(start=definition, end=end)


def book_fixture(independent=False):
    chapters = []
    for i, (chapter, article, title, question, path, symbol, lines) in enumerate(LESSONS):
        chapters.append(dict(
            key=chapter, title=CHAPTERS[i][0], goal=CHAPTERS[i][1], articles=[dict(
                key=article, title=title, question=question, source=source(path, symbol, lines),
                after=[LESSONS[i - 1][1]] if i else [],
                coverage=dict(stages=[("entry", "state", "branch", "result")[i]],
                              condition=title, observe=CHAPTERS[i][1],
                              **({"contrast": dict(condition="只提交没有子任务的普通任务",
                                                  observe="该任务无需等待子任务即可派发")} if i == 2 else {})),
                # The last two articles read the same source. Keep their reading
                # order but let both start once the import article is complete.
                **({"write_after": []} if independent else
                   {"write_after": ["import-plan"]} if i == 3 else {}),
            )],
        ))
    if independent:
        chapters[3]["articles"][0]["coverage"].update(
            stages=["branch", "result"],
            contrast=dict(condition="保留当前运行标识", observe="当前结果能正常写入"),
        )
    return {
        "title": TITLE,
        "promise": "跟一次真实操作理解项目入口：从 Web Chat 提交 /learn-plan，到确认导入、派发父子任务，最后看重做时如何忽略旧结果。",
        "parts": [
            {"title": "从 Chat 到任务看板", "goal": "看清命令受理、计划提案和看板落库的区别。", "chapters": chapters[:2]},
            {"title": "从派发到重做", "goal": "看清父子任务如何分工，以及一次结束回报属于哪次运行。", "chapters": chapters[2:]},
        ],
    }


def draft_fixture(source_info, revised=False):
    symbol = source_info["symbol"]
    start = source_info["start"]
    if symbol == "chat_command":
        return dict(
            introduction="打开 Latte Agent 的 Web Chat，输入 /learn-plan 并发送。先观察两件事：发送请求很快返回，任务提案要等工作流走到提交步骤才出现。",
            terms={"工作流": "Latte Agent 按顺序执行的一组步骤。", "会话编号": "告诉服务端这条命令发给哪个聊天会话。", "HTTP 202": "服务端已受理这条请求，后续工作可以继续在后台运行。"},
            explanation="Web Chat 的斜杠命令经过 /api/chat/command。这个函数把命令文本和会话编号交给后端。函数根据受理结果选 HTTP 状态码。要判断计划有没有生成，需要接着看聊天里是否出现可导入的提案。",
            example_input="当前 Web Chat 会话有效。在输入框发送 /learn-plan 梳理看板派发，并查看浏览器的 /api/chat/command 请求。",
            example_reason=("请求体提供会话编号和完整命令。处理函数把两者交给后端，后端受理后返回成功，处理函数因此选中 HTTP 202。直到看见计划提案，才能确认那份清单已经生成。" if revised else "按照配置执行后会给出适当反馈。"),
            example_result="请求受理时返回 HTTP 202，提案由后续的聊天事件提供。",
            notes={start + offset: note for offset, note in {
                0: "这个异步函数处理 Web Chat 发来的命令请求。", 1: "从服务端状态拿到应用后端。", 2: "把请求的 JSON 转成命令对象。",
                3: "这一层返回浏览器可读的状态码。", 4: "用会话编号和完整命令调用后端，并等待受理结果。",
                5: "后端受理成功时返回状态码二零二。", 6: "后端报错时这里映射成未找到。",
            }.items()},
            recap="先看请求是否被受理，再看聊天事件里有没有提案，二者对应不同阶段。",
            self_check="如果浏览器已经显示二零二，但聊天还没有任务提案，能说看板已有任务了吗？",
            answer="还不能。二零二只说明命令受理，计划提案和导入看板是后续步骤。",
        )
    if symbol == "import_tasks":
        return dict(
            introduction="上一章的 /learn-plan 跑出一份计划，Web Chat 弹出勾选框。先看一眼看板，再确认导入，就能区分提案和已创建的任务。",
            terms={"计划提案": "Chat 给出的候选工作清单，可在导入前查看。", "导入": "把确认过的清单提交给后端创建任务卡。", "任务编号": "看板保存卡片后给它分配的标识。"},
            explanation="导入端点把选好的任务交给看板后端处理，并以 JSON 回传结果。校验、创建任务和关联父子关系由下层导入逻辑负责。看板上的卡片此时有了编号，随后才可以派发。",
            example_input="Chat 给出一项父任务和一项子任务。在导入弹窗里同时选中它们并确认。",
            example_reason="点击确认后，网页向 /api/tasks/import POST 选中清单。处理函数把清单交给看板后端；创建成功时返回写入结果。",
            example_result="看板出现两张有父子关系的卡片，导入结果列出新建任务编号。",
            notes={start + offset: note for offset, note in {
                0: "这里是看板导入请求的入口。", 1: "取出可访问任务看板的应用状态。", 2: "解析请求体，获得用户确认导入的任务清单。",
                3: "导入成功返回结果数据，失败返回状态码和说明。", 4: "调用看板后端执行真正的导入。", 5: "等待任务导入处理结束。",
                6: "成功结果包装成网页可读的格式。", 7: "把看板导入错误转换成接口错误。",
            }.items()},
            recap="提案由 Chat 显示，点确认后才调用看板的导入接口，拿到任务编号后才能跟踪执行。",
            self_check="如果只浏览提案并关闭弹窗，这段导入代码会创建卡片吗？",
            answer="不会。需要网页提交导入请求，这个处理函数才会把清单交给看板后端。",
        )
    if symbol == "is_container_with_pending_children":
        return dict(
            introduction="看板上已有父任务和它的文章卡片。点父任务的派发按钮，先观察哪一张卡真正执行，再看代码如何判断父任务是不是容器。",
            terms={"父任务": "把多张卡片组织到一起的看板卡。", "子任务": "挂在父任务下面的一项独立工作。", "容器派发": "父任务承担汇总，由当前符合条件的子任务执行各自工作。"},
            explanation="派发入口先调用这个函数。只要有一个直接子任务还未结束，就走容器分支。已经完成和已经取消都会从这一步的待执行判断中排除。父任务最终能否标为完成，由后续的父子任务收尾逻辑另行判断。",
            example_input="看板上点写书任务的派发按钮。它下面直接挂了两章，第一章状态是完成，第二章状态是待办。",
            example_reason="函数查出书任务的直接子任务，列表不空。再检查是否至少有一个孩子尚未完成也未取消。第二章是待办，符合这个条件。",
            example_result="函数返回真，派发入口交给容器派发逻辑处理。第二章及其文章仍需满足自己的派发条件。",
            notes={start + offset: note for offset, note in {
                0: "根据任务编号判断它是否有需要处理的子任务。", 1: "从看板取出这个任务直接挂着的孩子。",
                2: "至少有一张子卡才能进入真分支。", 3: "取子任务列表用于继续判断。", 4: "逐张检查列表里的子卡片。",
                5: "只要找到一张既未完成也未取消的子卡，条件就成立。",
            }.items()},
            recap="点父任务后先查直接子任务；有还未结束的子任务就走容器派发，之后各卡再受自己的条件约束。",
            self_check="如果两章都已经完成，这个函数还会把书任务判作有待处理子任务的容器吗？",
            answer="不会。列表虽然非空，但没有任何子任务满足尚未完成且尚未取消的条件。",
        )
    start = source_info["start"]
    notes = {
        0: "本函数负责处理流程结束之后的状态回写。", 1: "看板内存里持有所有任务及其执行记录。",
        2: "任务编号说明这份结果属于哪张卡片。", 3: "完成结果可能是正常摘要，也可能是失败原因。",
        4: "即使返回了结果，也要区分用户是否已取消。", 5: "将当前时间交给后面的状态记录使用。",
        6: "用会话编号区分同一任务的各次运行。", 7: "返回值表示收尾处理是否出错，任务状态还要另看。",
        8: "先从看板取任务，下面要检查它当前的运行记录。", 9: "按任务编号找到对应的那张卡片。",
        10: "卡片不存在就返回错误，例如用户已经删除了它。", 11: "现在检查任务最近一次运行能不能接受这份结果。",
        12: "拿最近的运行记录，旧记录排在它前面。", 13: "运行必须尚未结束，且会话编号与本次回报相同。",
        14: "找不到合格记录说明这份回报不能改变任务。", 16: "正常跳过回报，后续写状态的代码不会执行。",
    }
    return dict(
        introduction="前一篇跟到看板派发。现在打开同一张文章卡，第一次执行取消后立即重做。第一次的后台流程稍晚才结束，看板收到这个旧结果会怎么处理？",
        terms={"任务编号": "看板卡片的编号，同一张卡重做时还用它。", "运行记录": "这张卡具体执行一次留下的记录。", "会话编号": "程序用来区分每次执行的另一张编号牌。", "结果回写": "流程结束以后，把结果写回看板卡片的动作。"},
        explanation="任务编号只能找到卡片。找到卡片之后还得核对这次回报的会话编号。代码只看最近一条运行，只有它还没结束且编号相同，才允许继续处理结果。回报被跳过时返回成功只表示处理结束，卡片没有被改动。",
        example_input="看板任务 LAT-102 先产生运行记录 A。取消后该任务再次派发，最新运行记录是 B，B 尚无结束时间。此时 A 的结束回调抵达。",
        example_result="看板保留 B 的进行中状态，A 这份回报不会写入 B 的执行记录。",
        example_reason="先用任务编号找到卡片；最近运行是 B。B 虽然尚未结束，但回报里的编号是 A，筛选失败，函数在写状态之前就返回。",
        notes={start + offset: note for offset, note in notes.items()},
        recap="任务编号找卡片，会话编号找执行。回报还必须对应最近的未结束执行。",
        self_check="如果 B 自己的结果来了，但 B 的运行记录已经有结束时间，还会处理一次吗？",
        answer="不会。即使会话编号相同，有结束时间也通不过筛选，因此不会重复写状态。",
    )


class Mock(BaseHTTPRequestHandler):
    counts = collections.Counter()

    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        prompt = json.dumps(request["messages"], ensure_ascii=False)
        if "只写过简单程序的读者写一篇文章" in prompt:
            lesson = next(item for item in LESSONS if item[5] in prompt)
            name = lesson[1]
            self.counts[name] += 1
            if self.server.fail_first_review and name in ("index", "readme") and self.counts[name] == 1:
                self.server.writers.wait(timeout=12)
            if name == "import-plan":
                assert "/tasks/import" in prompt and "post(import_tasks)" in prompt, "reviewed route missing from article material"
            info = source(*lesson[4:])
            response = draft_fixture(info, revised=self.counts[name] > 1)
            if "probe_sha256" in prompt:
                assert name == "receive-command"
                response.update(example_input="chat_command", example_result="found")
            if info["symbol"] == "apply_workflow_finish" and self.counts[name] == 1:
                response["notes"].pop(info["start"])
            content = json.dumps(response, ensure_ascii=False)
        elif "用只写过简单程序的读者视角审读" in prompt:
            self.counts["article-review"] += 1
            if "按照配置执行后会给出适当反馈。" in prompt:
                content = "VERDICT: REJECT\nexample_reason 太抽象，说明命令怎样交给后端、二零二代表什么、何时出现提案。"
            else:
                content = "VERDICT: PASS\n入门读者能用示例独立解释分支与执行结果，注释与给定代码一致。"
        elif "仅修订链路缺口" in prompt:
            self.counts["gap-patch"] += 1
            batch = self.counts["gap-patch"]
            assert LESSONS[0][3] not in prompt
            assert "readme 缺少 branch 的 contrast" in prompt
            if batch <= 2:
                assert "index 缺少 branch 的 contrast" in prompt
                article = book_fixture(independent=True)["parts"][1]["chapters"][0]["articles"][0]
                patch = {key: article[key] for key in ("key", "coverage")}
                if batch == 1:
                    patch["title"] = "不应越权改标题"
                else:
                    assert "本轮只允许修订 coverage" in prompt
            else:
                # The first valid batch is already checkpointed. Only the
                # remaining article may be requested by the next repair.
                assert "index 缺少" not in prompt and LESSONS[2][3] not in prompt
                assert "coverage.contrast.observe" in prompt
                article = book_fixture(independent=True)["parts"][1]["chapters"][1]["articles"][0]
                patch = {key: article[key] for key in ("key", "coverage")}
            edits = [patch]
            if batch == 2:
                # The broken sibling must not discard the correct index edit.
                broken = book_fixture(independent=True)["parts"][1]["chapters"][1]["articles"][0]
                broken["coverage"]["contrast"]["observe"] = ""
                edits.append({key: broken[key] for key in ("key", "coverage")})
            content = json.dumps({"articles": edits}, ensure_ascii=False)
        elif "全书增量修订" in prompt:
            self.counts["global-patch"] += 1
            assert "改成从 Chat 到看板" in prompt and "读完能掌握各个模块" in prompt
            assert all(lesson[1] in prompt for lesson in LESSONS)
            outline = book_fixture(independent=not self.server.fail_first_review)
            patch = dict(title=outline["title"], articles=[])
            if self.counts["global-patch"] > 1:
                assert "阻断问题指定的字段未修改" in prompt and "promise" in prompt
                patch["promise"] = outline["promise"]
            content = json.dumps(patch, ensure_ascii=False)
        elif "仅修订审阅点名的文章" in prompt:
            self.counts["outline-patch"] += 1
            lesson = LESSONS[1]
            assert "待修文章" in prompt and "scope fixture" in prompt
            assert LESSONS[3][3] not in prompt
            assert IMPORT_CALL in prompt
            if getattr(self.server, "timeout_first_patch", False):
                # A complete body replaces just the duplicate excerpt. Metadata
                # and secondary evidence still belong to the selected article.
                texts = []
                for message in request["messages"]:
                    body = message.get("content")
                    if isinstance(body, str):
                        texts.append(body)
                    elif isinstance(body, list):
                        texts.extend(part.get("text", "") for part in body)
                task = next(text for text in texts if "原片段：" in text)
                snippets = json.loads(task.split("原片段：", 1)[1].splitlines()[0])
                assert set(snippets) == {lesson[1]}, snippets
                assert "code" not in snippets[lesson[1]] and "definition_context" not in snippets[lesson[1]]
                assert snippets[lesson[1]]["source"]["symbol"] == "import_tasks"
                assert "相关源码索引：{}" in prompt
                assert "带绝对行号的固定版本函数体" in prompt and "async fn import_tasks(" in prompt
            if getattr(self.server, "timeout_first_patch", False):
                if self.counts["outline-patch"] == 4:
                    assert "未经授权或重复的文章" in prompt
                    assert any(m["role"] == "assistant" and "未授权变动" in json.dumps(m["content"], ensure_ascii=False)
                               for m in request["messages"])
                delay = {1: 3.5, 2: 6.5, 3: 3.5}.get(self.counts["outline-patch"], 0)
                time.sleep(delay)
            repair = dict(key=lesson[1], title=lesson[2],
                          question="确认后的请求交给哪个函数，后端又在哪一行把清单写成看板任务？",
                          source=source(*lesson[4:]),
                          supporting_sources=[import_implementation()[0]])
            # The writer may repeat unchanged dependencies from the draft.
            original = book_fixture(independent=not self.server.fail_first_review)["parts"][0]["chapters"][1]["articles"][0]
            repair.update(after=original["after"], write_after=original.get("write_after", original["after"]))
            if self.server.fail_dependency_edit:
                if self.counts["outline-patch"] == 2:
                    repair["after"] = []
                elif self.counts["outline-patch"] == 3:
                    assert "上次大纲修订未完成" in prompt and "after 为只读依赖" in prompt
            # Report a broader patch once and require the engine to reject it.
            if self.counts["outline-patch"] == (3 if getattr(self.server, "timeout_first_patch", False) else 1):
                extra = LESSONS[0]
                content = json.dumps({"articles": [repair, dict(
                    key=extra[1], title="未授权变动", question=extra[3], source=source(*extra[4:]),
                )]}, ensure_ascii=False)
            else:
                content = json.dumps({"articles": [repair]}, ensure_ascii=False)
        elif "你为初学者规划一本中文代码书" in prompt:
            self.counts["outline"] += 1
            if any('"backend": "code_graph"' in str(msg["content"]) for msg in request["messages"]):
                self.counts["graph"] += 1
            if EXISTING_OUTLINE_TITLE in prompt:
                self.counts["existing-outline"] += 1
            outline = book_fixture(independent=not self.server.fail_first_review)
            if self.counts["outline"] == 1:
                outline["parts"].reverse()
            elif self.counts["outline"] == 2:
                outline["title"] = "从零读懂 Latte Agent 整个项目"
                outline["promise"] = "读完能掌握各个模块、插件扩展和工作流执行全过程。"
            if self.counts["outline"] == 2 and not self.server.fail_first_review:
                del outline["parts"][1]["chapters"][0]["articles"][0]["coverage"]["contrast"]
                del outline["parts"][1]["chapters"][1]["articles"][0]["coverage"]["contrast"]
            content = json.dumps(outline, ensure_ascii=False)
        elif "分析大纲审阅为何暂停" in prompt:
            assert "PASS 与 EVIDENCE 冲突" in prompt
            self.counts["review-advisor"] += 1
            content = "verdict: warn\nreason: 审阅回执包含冲突指令。\nhint: 从检查点继续审阅，复用原草稿。"
        elif "审读中文编程书大纲" in prompt:
            self.counts["outline-review"] += 1
            if request.get("tools"):
                content = "审阅请求必须包含固定源码片段，并且不提供文件读取工具。"
            elif "复审文章 import-plan。" in prompt or "复审文章 import-plan, index, readme。" in prompt:
                self.counts["scoped-review"] += 1
                assert "async fn import_tasks(" in prompt and "async fn chat_command(" not in prompt
                assert IMPORT_CALL in prompt
                assert "后端又在哪一行" in prompt and "未授权变动" not in prompt
                if self.counts["scoped-review"] == 1:
                    assert "复审文章 import-plan, index, readme。" in prompt
                    content = json.dumps(dict(status="need_evidence", approved_articles=["index", "readme"],
                        reason="核实看板导入端点的服务端路由",
                        requests=[dict(article="import-plan", symbol="import_tasks",
                                       path="latte-agent-ui-server/src/lib.rs", anchor='"/tasks/import"')]),
                        ensure_ascii=False)
                elif self.server.fail_first_review and self.counts["scoped-review"] <= 5:
                    assert "复审文章 import-plan。" in prompt
                    # Exhaust the first three passes, then require a second pass after
                    # continuation. A stale 3/3 counter would pause a second time.
                    line = source(SOURCE_B, "import_tasks", 1)["start"] + self.counts["scoped-review"]
                    content = json.dumps(dict(status="need_evidence", reason="核对相邻实现行",
                        requests=[dict(article="import-plan", symbol="import_tasks",
                                       path=SOURCE_B, lines=dict(start=line, end=line))]), ensure_ascii=False)
                else:
                    assert "复审文章 import-plan。" in prompt
                    assert "supplemental" in prompt and "/tasks/import" in prompt and "post(import_tasks)" in prompt
                    history = next(text for m in request["messages"]
                                   for text in ([m["content"]] if isinstance(m["content"], str)
                                                else [part.get("text", "") for part in m["content"]])
                                   if "历次阻断问题及实际变动" in text)
                    changes, _ = json.JSONDecoder().raw_decode(history.split("历次阻断问题及实际变动 ", 1)[1])
                    assert changes[1]["issue"]["target"] == "promise"
                    assert "各个模块" in changes[1]["before"] and "Web Chat" in changes[1]["after"]
                    assert any(c["issue"]["target"] == "articles.import-plan.question" for c in changes)
                    content = json.dumps(dict(status="pass", approved_articles=["import-plan"],
                        resolutions=[dict(id=c["id"], evidence="核实了" + c["issue"]["target"] + "的变更") for c in changes],
                        reason="导入篇的路由、调用和实现匹配。"), ensure_ascii=False)
            elif "pub(crate) async fn chat_command(" not in prompt:
                content = "审阅请求必须包含固定源码片段。"
            elif getattr(self.server, "fail_first_review", False) and self.counts["outline-review"] <= 2:
                if self.counts["outline-review"] == 2:
                    assert "PASS 与 EVIDENCE 冲突" in prompt
                content = f"VERDICT: PASS\nEVIDENCE: import-plan import_tasks {SOURCE_B}"
            elif "历次阻断问题及实际变动" not in prompt and "读完能掌握各个模块、插件扩展和工作流执行全过程" in prompt:
                # GLM sometimes returns both a singleton "all" list and revision
                # conditions. Accept these locally without spending a correction call.
                content = json.dumps(dict(status="revise", scope=["all"],
                    reason="书名和目标承诺覆盖整个项目，证据只支持一次看板任务。",
                    issues=[dict(target="title", requirement="书名限定为 Chat 到看板"),
                            dict(target="promise", requirement="学习目标不能承诺全部模块")],
                    conditions=["改成从 Chat 到看板，并保留四篇的具体操作。"]), ensure_ascii=False)
            else:
                content = f"VERDICT: REJECT\nREVISE: import-plan\nAPPROVED: receive-command,index,readme\nEVIDENCE: import-plan import_tasks {SOURCE_B}\nscope fixture：导入篇应补齐处理器调用之后写入看板的关键行。"
        else:
            self.counts["other"] += 1
            content = "可以继续使用围绕源码证据的学习和写作工作流。"
        body = json.dumps({"id":"code2book-test","object":"chat.completion","created":0,"model":"deepseek-v4-flash","choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":30,"total_tokens":42}},ensure_ascii=False).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass


def config(port):
    blocks = []
    for name in ("deepseek-v4-flash", "MiniMax-M3", "glm-5.2", "deepseek-v4-pro"):
        blocks.append(f'''[[models.models]]
name = "{name}"
provider = "code2book-test"
api = "openai"
base_url = "http://127.0.0.1:{port}"
api_key = "local-fixture"
context_window = 64000
max_tokens = 4096
timeout_secs = 300
''')
    return "\n".join(blocks) + '''\n[models.tiers]
premium = "deepseek-v4-flash"
standard = "deepseek-v4-flash"
budget = "deepseek-v4-flash"
'''


def verify(book, web, measured=False):
    assert (book / "OUTLINE.md").is_file()
    outline = (book / "OUTLINE.md").read_text()
    assert outline.startswith(f"# {TITLE}\n")
    assert "验证条件为" in outline and "观察目标为" in outline
    positions = [outline.index(lesson[2]) for lesson in LESSONS]
    assert positions == sorted(positions)
    persisted = json.loads((book.parents[2] / ".latte/code2book" / book.name / "outline.json").read_text())
    expected = book_fixture(independent=not web)
    revised = expected["parts"][0]["chapters"][1]["articles"][0]
    revised["question"] = "确认后的请求交给哪个函数，后端又在哪一行把清单写成看板任务？"
    supporting, definition = import_implementation()
    revised["supporting_sources"] = [dict(supporting, definition=definition)]
    assert persisted["outline"] == expected, persisted["outline"]
    reviewed = persisted["review_sources"]["import-plan"]
    assert reviewed[0]["path"] == "latte-agent-ui-server/src/lib.rs", reviewed
    expected_lines = range(definition["start"] + 2, definition["start"] + 6) if web else ()
    assert reviewed[1:] == [
        dict(path=SOURCE_B, symbol="import_tasks", start=line, end=line, definition=definition)
        for line in expected_lines
    ], reviewed
    assert "latte-agent-ui-server/src/lib.rs" in outline
    for chapter, article, *_ in LESSONS:
        root = book / "chapters" / chapter
        md_name = "readme.article.md" if article == "readme" else f"{article}.md"
        html_name = "index.article.html" if article == "index" else f"{article}.html"
        md = (root / md_name).read_text()
        html = (root / html_name).read_text()
        assert "先认识这些词" in md and "用例子走一遍" in md and "// L" in md
        label = "固定版本实测" if measured and article == "receive-command" else "教学推演（未运行）"
        assert label in md and label in html
        citation = next(line.strip("`") for line in md.splitlines() if line.startswith("`latte-agent-ui-server/"))
        location, _, revision = citation.split(" · ")
        path, span = location.rsplit(":", 1)
        start, end = map(int, span.split("–"))
        pinned_source = subprocess.check_output(
            ["git", "show", f"{revision}:{path}"], cwd=book.parents[2], text=True,
        ).splitlines()
        annotated = md.split("````rust\n", 1)[1].split("\n````", 1)[0]
        _, raw_source = annotated.split("\n\n", 1)
        assert raw_source.splitlines() == pinned_source[start - 1:end], citation
        assert unescape(html.split("<pre><code>", 1)[1].split("</code></pre>", 1)[0]) == annotated
        if article == "import-plan":
            assert "### 补充源码" in md and "<h3>补充源码</h3>" in html
            assert IMPORT_CALL in md
            assert 'post(import_tasks)' in md and 'post(import_tasks)' in html
        assert f"]({md_name})" in (root / "README.md").read_text()
        assert f'href="{html_name}"' in (root / "index.html").read_text()
        assert 'href="../../index.html"' in html
    assert "待发布" not in "".join(p.read_text() for p in (book / "chapters").glob("*/README.md"))
    assert (book / "index.html").is_file()


def call_chat(binary, cwd, models, env, command, *, expect_failure=False):
    run = subprocess.run([binary, "chat", "--agents-config", str(models.parent / "agents.toml"), "--models-config", str(models), "--model-id", "deepseek-v4-flash", "--no-session-index"],
        cwd=cwd, env=env, input=f"{command}\n/quit\n", text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=100)
    if expect_failure:
        assert run.returncode != 0, run.stdout[-2000:]
    elif run.returncode or "失败：" in run.stdout:
        raise AssertionError(run.stdout[-6500:])
    return run.stdout


EXISTING_OUTLINE_TITLE = "Latte Agent 提案与派发原大纲"
EXISTING_OUTLINE = "docs/code2book-input.md"

BOOK_CMD = (
    f"/code2book format=both paths={SOURCE_A},{SOURCE_B} -- "
    "从 Web Chat 到看板，以 `chat_command`、`import_tasks`、"
    "`is_container_with_pending_children`、`apply_workflow_finish` 为四篇的源码锚点"
)


def web_flow(binary, cwd, models, env, book_store):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    assets = models.parent / "static"
    assets.mkdir()
    log_path = models.parent / "web.log"
    prefix = f"http://127.0.0.1:{port}"
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def api(path, body=None):
        request = urllib.request.Request(prefix + path, data=None if body is None else json.dumps(body).encode(), headers={"Content-Type":"application/json"})
        try:
            with opener.open(request, timeout=3) as response:
                raw = response.read()
        except urllib.error.HTTPError as error:
            raise AssertionError(f"{path}: {error.code} {error.read().decode()}") from error
        return json.loads(raw) if raw else None

    def wait(check, why, timeout=25):
        until = time.monotonic() + timeout
        while time.monotonic() < until:
            if process.poll() is not None:
                break
            try:
                value = check()
                if value:
                    return value
            except (OSError, ValueError):
                pass
            time.sleep(0.1)
        raise AssertionError(f"{why}\n{log_path.read_text()[-5000:]}")

    with log_path.open("w") as log:
        def start_server():
            return subprocess.Popen([binary,"ui","--port",str(port),"--static-dir",str(assets),"--models-config",str(models),"--agents-config",str(models.parent / "agents.toml"),"--model-id","deepseek-v4-flash"], cwd=cwd,
                env=dict(env,LATTE_DISPATCH_MAX_CONCURRENT="2"),stdout=log,stderr=subprocess.STDOUT)

        process = start_server()
        sid = None
        try:
            wait(lambda: api("/api/sessions") is not None, "no Web server")
            sid = api("/api/sessions",{})["session_id"]
            command = BOOK_CMD.replace(" -- ", f" outline={EXISTING_OUTLINE} -- ", 1)
            api("/api/chat/command",dict(session_id=sid, command=command))
            history_url = f"/api/session/history?id={sid}"
            failed = wait(lambda: next((
                event for event in api(history_url)
                if event["type"] == "WorkflowFinished" and event["name"] == "code2book"
                and event["status"] == "awaiting_review_decision"
            ), None), "review fixture did not pause the workflow")
            assert "PASS 与 EVIDENCE 冲突" in failed["summary"], failed
            assert Mock.counts["outline-review"] == 2, Mock.counts
            assert not list(book_store.glob("*/outline.json")), "a failed review must not publish"
            assert Mock.counts["outline"] == 2, Mock.counts
            accepted = [event["message"] for event in api(history_url)
                        if event["type"] == "Status" and "已转入后台运行" in event["message"]]
            assert accepted and all("完成。" not in message for message in accepted), accepted
            # The timed-out version had no review_evidence step. Resume from
            # that checkpoint shape and verify evidence is rebuilt from Git.
            session_log = cwd / ".latte/ui-sessions" / f"{sid}.jsonl"
            meta = json.loads(session_log.read_text().splitlines()[0])
            child_failure = next(event for event in api(history_url)
                                 if event["type"] == "WorkflowFinished" and event["name"] == "book_outline")
            checkpoint = Path(meta["agent_cwd"]) / ".latte/workflow-runs" / f"{child_failure['wf_id']}.jsonl"
            records = checkpoint.read_text().splitlines()
            steps = {entry.get("step_id"): entry for entry in map(json.loads, records) if entry["type"] == "step"}
            survey = json.loads(steps["survey"]["output"])
            assert set(survey["files"]) == {SOURCE_A, SOURCE_B}
            for path, symbols in [
                (SOURCE_A, ("chat_command", "import_tasks")),
                (SOURCE_B, ("import_tasks", "is_container_with_pending_children", "apply_workflow_finish")),
            ]:
                matches = survey["files"][path]["result"]["matches"]
                assert len(matches.splitlines()) == len(symbols), matches
                assert all(f"fn {name}(" in matches for name in symbols), matches
            assert json.loads(steps["review_evidence"]["output"])
            without_evidence = [line for line in records if json.loads(line).get("step_id") != "review_evidence"]
            assert len(without_evidence) < len(records)
            checkpoint.write_text("\n".join(without_evidence) + "\n")
            process.terminate()
            process.wait(timeout=5)
            process = start_server()
            wait(lambda: api("/api/sessions") is not None, "Web server did not restart")
            review_choice = wait(lambda: next((
                item for item in api(f"/api/chat/pending-prompts?id={sid}")
                if item["type"] == "ChoiceRequested" and item["layout"] == "workflow-review"
            ), None), "review decision was not restored")
            assert failed["wf_id"] in review_choice["choice_id"], review_choice
            assert [item["label"] for item in review_choice["options"]] == ["继续审阅", "让 Advisor 分析", "中止"]
            advisor = api("/api/chat/choice-answer", dict(session_id=sid, choice_id=review_choice["choice_id"], answer="advisor"))
            assert "审阅回执包含冲突指令" in advisor["analysis"], advisor
            assert Mock.counts["review-advisor"] == 1
            assert not list(book_store.glob("*/outline.json")), "Advisor analysis must leave publication paused"
            api("/api/chat/choice-answer", dict(session_id=sid, choice_id=review_choice["choice_id"], answer="continue"))
            wait(lambda: any(
                event["type"] == "Status" and "嵌套 workflow 'book_outline' 从断点续跑" in event["message"]
                for event in api(history_url)
            ), "resume did not reuse the nested outline checkpoint")
            repair_timeout = wait(lambda: next((
                event for event in api(history_url)
                if event["type"] == "WorkflowFinished" and event["name"] == "code2book"
                and "执行超时" in event.get("summary", "")
            ), None), "local repair did not reach its timeout")
            assert not list(book_store.glob("*/outline.json")), "a timed-out repair must not publish"
            assert "尚未收到响应头" in repair_timeout["summary"], repair_timeout
            timeout_id = next(event["sub_id"] for event in api(history_url)
                              if event["type"] == "RoleFinished" and event["status"] == "timeout")
            trace = (session_log.with_suffix("") / f"{timeout_id}.jsonl").read_text().splitlines()
            snapshot = next(event["ModelProgress"]["snapshot"] for event in map(json.loads, trace)
                            if event.get("ModelProgress", {}).get("event") == "timeout")
            assert snapshot["phase"] == "waiting_headers" and snapshot["first_progress_ms"] is None
            assert snapshot["model_id"] == "deepseek-v4-flash" and snapshot["request"] == 1
            assert any(event["type"] == "TimeoutWarning" and event["role_id"] == "tech_writer"
                       and event["soft_timeout_secs"] == 2 and event["hard_timeout_secs"] == 3
                       for event in api(history_url)), "custom soft warning was not delivered before the hard stop"
            repair_choice = wait(lambda: next((
                item for item in api(f"/api/chat/pending-prompts?id={sid}")
                if item["type"] == "ChoiceRequested" and repair_timeout["wf_id"] in item["choice_id"]
            ), None), "local repair did not retain a timeout decision")
            assert "重试未完成步骤" in [item["label"] for item in repair_choice["options"]], repair_choice
            assert "重新请求模型" in repair_choice["question"], repair_choice
            assert "下次有效工作上限为 6 秒" in repair_choice["question"], repair_choice
            assert Mock.counts["outline-patch"] == 1, Mock.counts
            api("/api/chat/choice-answer", dict(session_id=sid, choice_id=repair_choice["choice_id"], answer="continue"))
            retry_choice = wait(lambda: next((
                item for item in api(f"/api/chat/pending-prompts?id={sid}")
                if item["type"] == "ChoiceRequested" and item["layout"] == "workflow-timeout"
                and item["choice_id"] != repair_choice["choice_id"]
            ), None), "second timeout did not offer manual retry")
            assert "下次有效工作上限为 12 秒" in retry_choice["question"], retry_choice
            assert any(event["type"] == "TimeoutWarning" and event["role_id"] == "tech_writer"
                       and event["soft_timeout_secs"] == 2 and event["hard_timeout_secs"] == 6
                       for event in api(history_url)), "retry did not receive a doubled budget"
            assert Mock.counts["outline-patch"] == 2, Mock.counts
            process.terminate()
            process.wait(timeout=5)
            process = start_server()
            wait(lambda: api("/api/sessions") is not None, "Web server did not restart")
            wait(lambda: any(item["choice_id"] == retry_choice["choice_id"] and "12 秒" in item["question"]
                             for item in api(f"/api/chat/pending-prompts?id={sid}") if item["type"] == "ChoiceRequested"),
                 "doubled budget was not restored after restart")
            api("/api/chat/choice-answer", dict(session_id=sid, choice_id=retry_choice["choice_id"], answer="continue"))
            exhausted = wait(lambda: next((
                item for item in api(f"/api/chat/pending-prompts?id={sid}")
                if item["type"] == "ChoiceRequested" and "自动补证已用 3/3" in item["question"]
            ), None), "missing evidence budget decision")
            assert "追加 3 轮" in exhausted["question"]
            assert Mock.counts["scoped-review"] == 4
            assert not list(book_store.glob("*/outline.json"))
            api("/api/chat/choice-answer", dict(session_id=sid, choice_id=exhausted["choice_id"], answer="continue"))
            outline = wait(lambda: next(iter(book_store.glob("*/outline.json")), None), "Chat did not generate outline")
            book_id = outline.parent.name
            plan = wait(lambda: next((p for p in api(f"/api/chat/pending-prompts?id={sid}") if p["type"] == "PlanProposed"), None), "Chat did not submit plan")
            assert book_id in plan["plan_id"], plan["plan_id"]
            history = api(history_url)
            review_limits = [event["detail"] for event in history
                             if event["type"] == "RoleStarted" and event["role_id"] == "reviewer"]
            assert review_limits and all("hard_timeout_secs=900" in detail for detail in review_limits)
            # Both model calls share a single resumed dispatch and its deadline.
            resumed, = [event for event in history
                        if event["type"] == "RoleStarted" and event["role_id"] == "tech_writer"
                        and "hard_timeout_secs=12)" in event["detail"]]
            trace = session_log.with_suffix("") / f"{resumed['sub_id']}.jsonl"
            assert sum("ModelRawOut" in json.loads(line) for line in trace.read_text().splitlines()) == 2
            assert any(event["type"] == "Status" and "模型链最长等待窗口为 300 秒" in event["message"]
                       for event in history)
            outline_runs = {
                event["wf_id"] for event in history
                if event["type"] == "WorkflowStarted" and event["name"] == "book_outline"
            }
            evidence_events = [
                event["content"] for event in history
                if event["type"] == "WorkflowTurn" and event.get("wf_id") in outline_runs
                and event["step_id"] in {"survey", "review_evidence"}
            ]
            dispatch_events = [
                event["task"] for event in history
                if event["type"] == "DelegateStarted" and event.get("wf_id") in outline_runs
            ]
            assert evidence_events and dispatch_events
            public_payload_bytes = {
                "evidence": sum(len(item.encode()) for item in evidence_events),
                "dispatch": sum(len(item.encode()) for item in dispatch_events),
            }
            print("Outline UI payload bytes:", public_payload_bytes)
            # The budget-resume fixture adds four evidence/dispatch pairs.
            # Keep the original cap for the rest and bound each extra status.
            extra = evidence_events[-4:] + dispatch_events[-4:]
            assert len(extra) == 8 and all(len(item.encode()) <= 64 for item in extra), extra
            assert sum(len(item.encode()) for item in evidence_events[:-4] + dispatch_events[:-4]) < 1024, public_payload_bytes
            assert not api("/api/tasks"), "the command should wait for import approval"
            partial = json.loads(json.dumps(plan["tasks"]))
            partial[0]["subtasks"].pop()
            try:
                api("/api/tasks/import", dict(tasks=partial))
            except AssertionError as error:
                assert "完整书籍任务树" in str(error), error
            else:
                raise AssertionError("an incomplete book plan was accepted")
            proposal = dict(plan_id=plan["plan_id"], tasks=plan["tasks"], session_id=sid)
            for invalid in ([], [{"title": "replacement"}], plan["tasks"][0]["subtasks"][:1],
                            [{"title": "wrapper", "subtasks": plan["tasks"]}]):
                try:
                    api("/api/tasks/import", dict(proposal, tasks=invalid))
                except AssertionError as error:
                    assert "/api/tasks/import: 400" in str(error), error
                else:
                    raise AssertionError("invalid selection consumed the book proposal")
                assert not api("/api/tasks")
                assert any(p.get("plan_id") == plan["plan_id"]
                           for p in api(f"/api/chat/pending-prompts?id={sid}"))
            ids = api("/api/tasks/import", proposal)["created"]
            # Only a confirmed retry may dismiss the plan in another tab.
            try:
                api("/api/tasks/import", proposal)
            except AssertionError as error:
                assert str(error) == "/api/tasks/import: 409 PLAN_ALREADY_IMPORTED", error
            else:
                raise AssertionError("an approved plan was imported twice")
            try:
                api("/api/tasks/import", dict(tasks=plan["tasks"]))
            except AssertionError as error:
                assert "已经导入" in str(error), error
            else:
                raise AssertionError("the same book was imported twice")
            assert len(ids) == 1 + 2 * len(LESSONS), ids
            api(f"/api/tasks/{ids[0]}/dispatch",{})

            def finished():
                rows = [t for t in api("/api/tasks") if t["id"] in ids]
                return rows if len(rows) == len(ids) and all(t["state"] == "done" for t in rows) else None

            rows = wait(finished, "book did not finish through the board scheduler", timeout=40)
            assert all(t.get("doc_path") for t in rows), rows
            articles = [t for t in rows if t["task_type"] == "code2book_article"]
            assert len(articles) == len(LESSONS)
            runs = [next(t for t in articles if lesson[1] in t["doc_path"])["runs"][0]
                    for lesson in LESSONS]
            assert runs[1]["started_at"] >= runs[0]["ended_at"], runs
            assert min(r["started_at"] for r in runs[2:]) >= runs[1]["ended_at"], runs
            assert max(r["started_at"] for r in runs[2:]) < min(r["ended_at"] for r in runs[2:]), runs
            for task in articles:
                quoted = urllib.parse.urlencode({"path":task["doc_path"]})
                with opener.open(prefix + "/api/doc?" + quoted) as response:
                    assert "源码与中文注释" in response.read().decode()
            root_id = next(t["id"] for t in rows if t["task_type"] == "code2book_book")
            exports = f"/api/tasks/{root_id}/book-exports"
            assert api(exports) == []
            before = Mock.counts.copy()
            index = cwd / "docs/books" / book_id / "index.html"
            expected = index.read_bytes()
            index.unlink()
            index.mkdir()
            try:
                api(exports, {"format": "both"})
            except AssertionError as error:
                assert "文件路径被目录占用" in str(error), error
            else:
                raise AssertionError("export succeeded with an occupied target")
            assert api(exports)[0]["status"] == "failed"
            index.rmdir()
            assert "已导出" in api(exports, {"format": "both"})["message"]
            assert api(exports)[0]["status"] == "completed" and index.read_bytes() == expected
            assert Mock.counts == before
            return cwd / "docs/books" / book_id
        except Exception:
            if sid:
                history = api(f"/api/session/history?id={sid}")
                print("recent events:", [(event["type"], event.get("step_id"), event.get("status"), event.get("summary", "")[:120])
                                          for event in history[-20:]])
                print("board:", [(task["id"], task["state"], task.get("history", [])[-2:])
                                 for task in api("/api/tasks")])
            print("mock calls:", dict(Mock.counts))
            raise
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", type=Path, default=ROOT / "target/debug/latte-agent")
    ap.add_argument("--current-project", action="store_true", help="write an example book into the current project")
    ap.add_argument("--web", action="store_true", help="exercise Web Chat import and the board scheduler in a temporary checkout")
    args = ap.parse_args()
    if args.web and args.current_project:
        ap.error("--web uses temporary board data")
    server = ThreadingHTTPServer(("127.0.0.1", 0), Mock)
    server.fail_dependency_edit = not (args.web or args.current_project)
    server.fail_first_review = args.web
    server.writers = threading.Barrier(2)
    server.timeout_first_patch = args.web
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        with tempfile.TemporaryDirectory(prefix="latte-book-chat-") as temp:
            tmp = Path(temp)
            home = tmp / "home"
            (home / "workflows.d").mkdir(parents=True)
            (home / "workflows.d" / "learn_plan.toml").write_text((ROOT / "config/workflows/learn_plan.toml").read_text())
            if args.web:
                outline = (ROOT / "config/workflows/book_outline.toml").read_text()
                (home / "workflows.d" / "book_outline.toml").write_text(
                    outline.replace('id = "draft"', 'id = "draft"\nsoft_timeout_secs = 2\nhard_timeout_secs = 3', 1)
                )
            models = tmp / "models.toml"
            models.write_text(config(server.server_port))
            roles = []
            for role in ("manager", "tech_writer", "reviewer", "advisor"):
                roles.append(f'''[roles.{role}]
id = "{role}"
name = "{role}"
category = "planning"
model_tier = "standard"
model_chain = ["deepseek-v4-flash"]
tools = ["read"]
''')
            (tmp / "agents.toml").write_text("\n".join(roles))
            env = dict(os.environ, LATTE_HOME=str(home))
            env.pop("LATTE_BOOK_EXPERIMENT_CONFIG", None)
            env.pop("LATTE_BOOK_EXPERIMENT_DIR", None)
            cwd = ROOT if args.current_project else tmp / "checkout"
            if cwd != ROOT:
                subprocess.run(["git", "clone", "--quiet", "--shared", str(ROOT), str(cwd)], check=True)
            book_store = cwd / ".latte/code2book"
            if args.web:
                previous = f"# {EXISTING_OUTLINE_TITLE}\n\n## Chat 提案与看板导入\n\n## 派发、状态和重做\n"
                outline_input = cwd / EXISTING_OUTLINE
                outline_input.write_text(previous)
                subprocess.run(["git", "add", "--", EXISTING_OUTLINE], cwd=cwd, check=True)
                subprocess.run(
                    ["git", "-c", "user.name=Code2book fixture", "-c", "user.email=fixture@example.invalid",
                     "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false",
                     "commit", "--quiet", "-m", "Add existing outline fixture"],
                    cwd=cwd, check=True,
                )
                book = web_flow(args.bin.resolve(), cwd, models, env, book_store)
                assert Mock.counts["existing-outline"] == 2, Mock.counts
                assert outline_input.read_text() == previous
            else:
                # A mistyped checkpoint is a local error even when stdin is piped.
                before_resume = Mock.counts.copy()
                missing = call_chat(args.bin.resolve(), cwd, models, env, "/wf-resume wf-book_outline-missing", expect_failure=True)
                assert "读不到 checkpoint" in missing, missing[-1500:]
                assert Mock.counts == before_resume, Mock.counts
                before = set(book_store.glob("*/outline.json"))
                command = BOOK_CMD.split(" -- ", 1)[0]
                if server.fail_dependency_edit:
                    # Exhaust the retry, then resume the root from its nested
                    # failure, as opposed to a non-terminal timeout decision.
                    failed = call_chat(args.bin.resolve(), cwd, models, env, command, expect_failure=True)
                    assert "after 为只读依赖" in failed, failed[-2000:]
                    assert set(book_store.glob("*/outline.json")) == before
                    root, = (cwd / ".latte/workflow-runs").glob("wf-code2book-*.jsonl")
                    command = f"/wf-resume {root.stem}"
                chat = call_chat(args.bin.resolve(), cwd, models, env, command)
                created = set(book_store.glob("*/outline.json")) - before
                assert len(created) == 1, chat[-6500:]
                book_id = created.pop().parent.name
                assert f"plan-workflow:code2book_plan:{book_id}" in chat, chat[-3000:]
                assert "1 本书 · 4 章 · 4 篇文章 · 0 条写作依赖" in chat, chat[-3000:]
                if not args.current_project:
                    checkpoint = cwd / ".latte/workflow-runs" / f"{book_id}.jsonl"
                    records = [json.loads(line) for line in checkpoint.read_text().splitlines()]
                    reviews = [row for row in records if row.get("output_key") == "outline_review"]
                    assert reviews[-2]["decision"]["evidence"]["iters"] >= 1
                    assert reviews[-1]["decision"]["progress"]["iters"] == 0
                    assert reviews[-1]["decision"]["progress"]["total"] == reviews[-2]["decision"]["progress"]["total"]
                    ledgers = [json.loads(row["output"].split("BOOK_REVIEW ")[-1])["ledger"]
                               for row in records if row.get("output_key") == "outline_review"]
                    assert set(ledgers[-1]) == {lesson[1] for lesson in LESSONS}
                    assert all(item["status"] == "approved" for item in ledgers[-1].values())
                    assert ledgers[-2]["import-plan"]["status"] == "needs_evidence"
                    assert ledgers[-3]["receive-command"] == ledgers[-2]["receive-command"] == ledgers[-1]["receive-command"]
                    for key in ("index", "readme"):
                        assert ledgers[-3][key]["version"] != ledgers[-2][key]["version"]
                        assert ledgers[-2][key] == ledgers[-1][key]
                    checkpoint.unlink()
                    snapshot = book_store / book_id / "outline.json"
                    saved_snapshot = snapshot.read_bytes()
                    damaged = json.loads(saved_snapshot)
                    damaged["review_sources"]["import-plan"][0]["path"] = "missing-reviewed-evidence.rs"
                    snapshot.write_text(json.dumps(damaged))
                    before_rejection = Mock.counts.copy()
                    try:
                        call_chat(args.bin.resolve(), cwd, models, env, f"/book-plan {book_id}")
                    except AssertionError as error:
                        assert "文章 import-plan 的写作材料不可用" in str(error), error
                        assert "plan-workflow:code2book_plan:" not in str(error), error
                    else:
                        raise AssertionError("a book plan was issued with unavailable reviewed evidence")
                    finally:
                        snapshot.write_bytes(saved_snapshot)
                    assert before_rejection == Mock.counts, Mock.counts
                if not args.current_project:
                    env["LATTE_BOOK_EXPERIMENT_DIR"] = str(tmp / "receipts")
                    probe = tmp / "probe"
                    probe.write_text("#!/bin/sh\nread name\ngrep -q \"fn $name(\" " + SOURCE_A + " && echo found\n")
                    probe.chmod(0o700)
                    reference = f"{book_id}/chat-entry/receive-command"
                    probe_config = tmp / "experiments.json"
                    probe_config.write_text(json.dumps({reference: dict(
                        repo=str(cwd.resolve()), revision=json.loads(saved_snapshot)["revision"],
                        probe=str(probe), probe_sha256=hashlib.sha256(probe.read_bytes()).hexdigest(),
                        input="chat_command", expect="found")}))
                    env["LATTE_BOOK_EXPERIMENT_CONFIG"] = str(probe_config)
                for chapter, article, *_ in LESSONS:
                    call_chat(args.bin.resolve(), cwd, models, env, f"/book-write {book_id}/{chapter}/{article}")
                book = cwd / "docs/books" / book_id
            verify(book, args.web, measured=not (args.web or args.current_project))
            if not (args.web or args.current_project):
                receipt = tmp / "receipts" / f"{reference}.json"
                measured_at = receipt.stat().st_mtime_ns
                before_reuse = Mock.counts.copy()
                page = book / "chapters/chat-entry/receive-command.html"
                expected_page = page.read_bytes()
                page.unlink()
                reuse_log = call_chat(args.bin.resolve(), cwd, models, env, f"/book-write {reference}")
                assert "已复用验收稿" in reuse_log and page.read_bytes() == expected_page, reuse_log[-1800:]
                pages_before = {p: p.stat().st_mtime_ns for p in book.rglob("*") if p.is_file()}
                batch = call_chat(args.bin.resolve(), cwd, models, env, f"/book-write --incremental {book.name}")
                assert batch.count("已复用验收稿") >= len(LESSONS), batch[-1800:]
                assert all(p.stat().st_mtime_ns == old for p, old in pages_before.items())
                assert receipt.stat().st_mtime_ns == measured_at and Mock.counts == before_reuse, Mock.counts
            env.pop("LATTE_BOOK_EXPERIMENT_CONFIG", None)
            env.pop("LATTE_BOOK_EXPERIMENT_DIR", None)
            before_export = {k: v for k, v in Mock.counts.items() if k != "other"}
            article_html = book / "chapters/dispatch-work/index.article.html"
            article_md = book / "chapters/handling-retries/readme.article.md"
            expected_html = article_html.read_bytes()
            expected_md = article_md.read_bytes()
            if not args.current_project:
                article_html.unlink()
                article_md.unlink()
            store = cwd / ".latte/code2book" / book.name
            status = store / "exports/html.json"
            if not (args.web or args.current_project):
                def failed_export(reason):
                    command = f"/book-export {book.name} html"
                    try:
                        call_chat(args.bin.resolve(), cwd, models, env, command)
                    except AssertionError as error:
                        assert reason in str(error), error
                    failure = json.loads(status.read_text())
                    assert failure["status"] == "failed" and failure["retry"] == command, failure
                    assert reason in failure["error"], failure
                    assert not article_html.exists(), "an earlier page was published before preflight finished"

                draft_path = store / "published/chat-entry/receive-command.json"
                approved = draft_path.read_bytes()
                draft = json.loads(approved)
                draft["introduction"] += "这句话在验收后被修改。"
                draft_path.write_text(json.dumps(draft, ensure_ascii=False))
                failed_export("与验收版本不符")
                draft_path.write_bytes(approved)
                article_md.mkdir()
                failed_export("文件路径被目录占用")
                article_md.rmdir()
            export_log = call_chat(args.bin.resolve(), cwd, models, env, f"/book-export {book.name} html")
            assert "已导出" in export_log and article_html.read_bytes() == expected_html, export_log[-3000:]
            assert article_md.read_bytes() == expected_md
            if not (args.web or args.current_project):
                assert "固定版本实测" in (book / "chapters/chat-entry/receive-command.html").read_text()
            delivery = json.loads(status.read_text())
            assert delivery["status"] == "completed" and len(delivery["articles"]) == len(LESSONS)
            assert delivery["embedded_sources"] and delivery["revision"] == json.loads((store / "outline.json").read_text())["revision"]
            for filename, digest in delivery["pages"].items():
                assert hashlib.sha256((cwd / filename).read_bytes()).hexdigest() == digest, filename
            if not (args.web or args.current_project):
                for fmt in ("md", "both"):
                    call_chat(args.bin.resolve(), cwd, models, env, f"/book-export {book.name} {fmt}")
                    report = json.loads((store / f"exports/{fmt}.json").read_text())
                    assert report["status"] == "completed" and report["articles"] == delivery["articles"]
                    expected = {p: d for p, d in delivery["pages"].items() if fmt == "both" or p.endswith(".md")}
                    assert report["pages"] == expected
            assert before_export == {k: v for k, v in Mock.counts.items() if k != "other"}, Mock.counts
            assert Mock.counts["graph"] and Mock.counts["outline"] == 2, Mock.counts
            assert Mock.counts["global-patch"] == 2, Mock.counts
            assert Mock.counts["gap-patch"] == (0 if args.web else 3), Mock.counts
            assert Mock.counts["outline-review"] == (10 if args.web else 4), Mock.counts
            assert Mock.counts["outline-patch"] == (4 if args.web else 2 + int(server.fail_dependency_edit)), Mock.counts
            assert Mock.counts["scoped-review"] == (6 if args.web else 2), Mock.counts
            assert [Mock.counts[lesson[1]] for lesson in LESSONS] == [2, 1, 1, 2], Mock.counts
            if not (args.web or args.current_project):
                # Changing one approved probe must invalidate only its article.
                env["LATTE_BOOK_EXPERIMENT_DIR"] = str(tmp / "receipts")
                env["LATTE_BOOK_EXPERIMENT_CONFIG"] = str(probe_config)
                probe.write_text(probe.read_text() + "# revised implementation\n")
                policy = json.loads(probe_config.read_text())
                policy[reference]["probe_sha256"] = hashlib.sha256(probe.read_bytes()).hexdigest()
                probe_config.write_text(json.dumps(policy))
                previous = Mock.counts.copy()
                call_chat(args.bin.resolve(), cwd, models, env, f"/book-write --incremental {book.name}")
                assert Mock.counts - previous == {"receive-command": 1, "article-review": 1}, Mock.counts
                previous = Mock.counts.copy()
                call_chat(args.bin.resolve(), cwd, models, env, f"/book-write --force {reference}")
                assert Mock.counts - previous == {"receive-command": 1, "article-review": 1}, Mock.counts
                image = tmp / "diagram.png"
                image.write_bytes(base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII="))
                note = tmp / "note.txt"
                note.write_text("离线附件")
                for source_path, caption in [(image, "流程图"), (note, "实验说明")]:
                    subprocess.run(["python3", str(ROOT / "scripts/book-asset.py"), reference,
                                    str(source_path), "--label", caption], cwd=cwd, check=True)
                previous = Mock.counts.copy()
                call_chat(args.bin.resolve(), cwd, models, env, f"/book-export {book.name} both")
                exported = json.loads((store / "exports/both.json").read_text())
                assert len(exported["assets"]) == 2 and Mock.counts == previous
                for path, digest in exported["assets"].items():
                    assert hashlib.sha256((cwd / path).read_bytes()).hexdigest() == digest
                    target = "../../assets/" + Path(path).name
                    assert target in page.read_text() and target in page.with_suffix(".md").read_text()
                assert "<img src=" in page.read_text() and "![流程图]" in page.with_suffix(".md").read_text()
                original_page = page.read_bytes()
                call_chat(args.bin.resolve(), cwd, models, env, f"/book-write --incremental {book.name}")
                assert page.read_bytes() == original_page and Mock.counts == previous
                next((store / "assets").rglob("*.png")).write_bytes(b"corrupt")
                try:
                    call_chat(args.bin.resolve(), cwd, models, env, f"/book-export {book.name} both")
                except AssertionError as error:
                    assert "摘要或格式不符" in str(error), error
                assert json.loads((store / "exports/both.json").read_text())["status"] == "failed"
                assert page.read_bytes() == original_page
            print(f"PASS {book} {dict(Mock.counts)}")
    finally:
        server.shutdown()


if __name__ == "__main__":
    main()
