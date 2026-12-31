"""Offline publication test with an independent, deterministic review endpoint."""
import hashlib
import json
import tomllib
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
import urllib.request
from urllib.error import HTTPError
from http.server import ThreadingHTTPServer

import code2book_callback_chat as fixture


class Editor(fixture.Writer):
    def reply(self, prompt):
        if "你是逐项核对正文断言" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            assert set(packet)=={"source","sections","later","checks","question"}
            assert 1<=len(packet["checks"])<=3 and "annotation" not in prompt and "_blocks" not in prompt
            assert all(v["priority"] in ("core","later","support","incidental") for v in packet["checks"].values())
            status=self.server.claim
            quote=next(k for k,v in packet["sections"].items() if v["field"]=="example_result")
            if status=="invented":
                quote="这是伪造的一条引文。"
                status="explained"
            return {k:dict(label=status,reason="该示例给出了固定的返回数字。",citation=quote) for k in packet["checks"]}
        if "你是教学试读修订编辑" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            assert packet["candidate"]==self.server.fixed["replacement"]
            assert packet["lines"] and "新题答案专用" not in prompt
            assert len(packet["issues"])==1 and packet["issues"][0]["quote"]=="返回语句"
            if "上次输出未通过校验" not in prompt:
                return dict(quote="这个函数",replacement="该函数",reason="这里只改动无关文字。")
            assert "完整的试读问题原文" in prompt
            return dict(quote="返回语句",replacement="最后一行代码",reason="说明返回整数的具体位置。")
        if "你是开场设问核对员" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            assert set(packet)=={"questions","sections"} and len(packet["questions"])==1
            assert set(packet["sections"]) <= {"explanation","example_input","example_reason","example_result","recap"}
            assert "新题答案专用" not in prompt
            section=packet["sections"]["explanation"]
            assert section in (self.server.fixed["replacement"],getattr(self.server,"taught",{}).get("replacement"))
            if getattr(self.server,"missing_answer",False):
                return [dict(label="revise",field="",quote="",reason="后文没有回应设问。")]
            quote=section if "上次输出未通过校验" in prompt else "伪造的解答。"
            return [dict(label="pass",field="explanation",quote=quote,reason="讲解明确给出了返回值。")]
        if "你是独立教学试读员" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            expected={"question","field","candidate"}
            if packet["field"]=="introduction" and "只检查主线与旁支" in prompt and "example_input" in packet:
                assert isinstance(packet["example_input"],str)
                expected.add("example_input")
            assert set(packet)==expected
            if "最后一行代码" in packet["candidate"]:
                assert packet["candidate"]==self.server.taught["replacement"]
                assert "前文有介绍过这个术语吗" not in prompt
                passing=dict(label="pass",quote="最后一行代码",reason="说明了最后返回的数字。",fix="")
                if "只检查术语与动作" in prompt:
                    return [passing]
                if not self.server.clear:
                    passing.update(label="revise",fix="这里为什么要解释最后一行？")
                return dict(optional_branches=[],finding=passing)
            assert packet["candidate"]==self.server.fixed["replacement"]
            assert "新题答案专用" not in prompt
            if "只检查术语与动作" in prompt:
                assert "只检查主线与旁支" not in prompt
                quote="返回语句" if getattr(self.server,"bad_focus",False) or "上次输出未通过校验" in prompt else "候选外的句子"
                return [dict(label="pass",quote="这个函数",reason="指向当前讨论的函数。",fix=""),
                        dict(label="unsure",quote=quote,reason="无法判断是否学过这个术语。",fix="前文有介绍过这个术语吗？")]
            assert "只检查主线与旁支" in prompt
            quote="不在段落内" if getattr(self.server,"bad_focus",False) else "返回语句"
            return dict(optional_branches=[],finding=dict(label="pass",quote=quote,reason="本段紧扣返回值展开。",fix=""))
        if "你是技术退回修订编辑" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            assert packet["candidate"]==self.server.patch["replacement"]
            assert packet["protected"]==[] and packet["field"]=="explanation"
            assert len(packet["conflicts"])==1 and packet["conflicts"][0]["key"]=="omissions"
            assert packet["conflicts"][0]["quotes"][0]["at"]=="a.c:1"
            assert "新题答案专用" not in prompt
            if "上次输出未通过校验" not in prompt:
                return dict(quote="不存在的整段",replacement="某个常量",reason="核对本篇的常量来源。")
            assert "准确引用唯一" in prompt
            return dict(quote="返回语句",replacement="这个函数的返回语句",reason="明确常量来自哪个函数。")
        if "你是修订事实差异审核员" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            assert set(packet)=={"revision","before","edit","lines"}
            assert "区分举例和穷举" in prompt
            assert packet["edit"] in (self.server.patch,getattr(self.server,"fixed",None),getattr(self.server,"taught",None))
            source=next(k for k,v in packet["lines"].items() if "return 64" in v)
            checks={k:dict(label="supported",reason="函数直接返回常量六十四，没有附加条件。",refs=[source])
                    for k in ("changes","omissions","premise","answer")}
            if self.server.audit=="partial":
                self.server.audit="complete_partial"
                checks["changes"]["label"]="conflict"
                del checks["premise"]
                checks["answer"]=[checks["answer"]]
                return checks
            if self.server.audit=="complete_partial":
                assert "本次只提交 premise、answer" in prompt
                self.server.audit="supported"
                return {k:checks[k] for k in ("premise","answer")}
            if self.server.audit=="overwrite":
                self.server.audit="overwrite_retry"
                checks["changes"]["label"]="conflict"
                del checks["answer"]
                return checks
            if self.server.audit=="overwrite_retry":
                return checks
            if self.server.audit=="retry":
                self.server.audit="correct_array"
                checks["changes"]=[checks["changes"]]
                return checks
            if self.server.audit=="correct_array":
                assert "changes 必须是单个对象" in prompt and "本次只提交 changes" in prompt
                self.server.audit="supported"
                return {"changes":checks["changes"]}
            if self.server.audit=="body":
                checks["omissions"]["label"]="conflict"
                if "前次校验失败" in prompt:
                    assert "本次只提交 omissions" in prompt
                    checks["omissions"]["basis"]=dict(kind="premise",quote="返回语句")
                    return {"omissions":checks["omissions"]}
                else:
                    checks["omissions"]["basis"]=dict(kind="removed",quote="不存在的原句")
                return checks
            if self.server.audit=="invalid":
                checks["changes"]["refs"]=["missing.c:999"]
            else:
                checks["answer"]["label"]=self.server.audit
            return checks
        if "你是复测卡点编辑" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            assert packet["candidate"]==self.server.patch["replacement"]
            assert len(packet["feedback"])==2 and packet["lines"] and "two" in packet["later"]
            assert all(t["issues"] for t in packet["feedback"])
            assert "新题答案专用" not in prompt
            route=self.server.route
            if route=="bridge" and "上次输出未通过校验" not in prompt:
                return dict(route=route,reason="补充返回常量的含义。",target="two",replacement="如图所示，返回常量。")
            if route=="bridge":
                assert "没有提供图解依据" in prompt
            return dict(route=route,reason="补充返回常量的含义。",
                        target="two" if route=="bridge" else "",
                        replacement=packet["candidate"]+"重复调用也不会改变常量。" if route=="bridge" else "")
        if "你是局部修订编辑" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            if packet.get("priority"):
                assert packet["same_block"] == []
                assert packet["priority"]["level"] in ("support","core")
                assert packet["field"]=="example_result" and packet["check"]["at"]=="a.c:1"
            else:
                assert [c["id"] for c in packet["same_block"]] == ["exercise"]
                assert packet["same_block"][0]["fix"] == "说明多次调用如何应用。"
            assert "explanation" in prompt
            return self.server.patch
        if "你是只写过简单程序的初学者" in prompt or "你是独立的理解验收教师" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            if "你是只写过简单程序的初学者" in prompt:
                assert set(packet)=={"title","question","exercise","sections"}
                assert "仍然得到相同的整数六十四" not in prompt and "_blocks" not in prompt
                assert "新题答案专用" not in prompt
                if getattr(self.server,"short_answer",False):
                    if "上次输出未通过校验" not in prompt:
                        return dict(retell="函数交回同一个数字。",response="是",stuck="")
                    assert "response 有 1 字" in prompt
                    self.server.short_answer=False
                self.server.roles.append("novice")
                return dict(retell="函数交回同一个数字。",response="再次调用也不会发生变化。",stuck=None)
            assert set(packet)=={"page","reference","learner","rubric"}
            assert packet["learner"]["response"]=="再次调用也不会发生变化。"
            if packet["page"]["exercise"]=="如果调用三次会怎样？":
                assert packet["reference"]=="新题答案专用，仍得到六十四。"
                assert packet["rubric"]["exercise"]==packet["page"]["exercise"]
            else:
                assert "仍然得到相同的整数六十四" in packet["reference"]
            self.server.roles.append("teacher")
            if self.server.exam_ref=="retry":
                self.server.exam_ref="explanation"
                return {"bad":"missing fields"}
            checks={k:dict(label="pass",reason="能从固定的返回语句推导结果。",fix="",refs=[self.server.exam_ref]) for k in packet["rubric"]}
            if getattr(self.server,"needs_edit",False):
                checks["exercise"].update(label="revise",fix="说明多次调用如何应用。")
                checks["retell"].update(label="revise",fix="解释固定返回值的含义。")
            return checks
        if "你是入门读物的教学编辑" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            assert set(packet)=={"question","checks"}
            assert set(packet["checks"])=={"two#claim","three#claim"}
            assert "六十四" not in prompt and "_blocks" not in prompt
            return {k:dict(question=("首次调用返回什么？" if i==1 else "另一次调用返回什么？"),criterion="指出返回值与函数体中常量的关系。")
                    for i,k in enumerate(packet["checks"],1)}
        if "你是面向初学者的技术编辑" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            assert packet["selected"]=="two#claim" and packet["previous"]["label"]=="unsure"
            assert "three#claim" not in prompt and "_blocks" not in prompt
            return dict(question="调用后能拿到哪个数？",criterion="能从返回语句找到对应的常量。")
        if "你是独立的源码事实复核员" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            assert set(packet)=={"revision","focus","checks","lines"}
            assert packet["lines"]=={"1":"int alloc(void) { return 64; }"}
            assert set(packet["checks"])=={"two#claim"}
            return {"two#claim":dict(label=self.server.fact_label,reason="返回语句直接给出常量。",lines=[self.server.fact_line])}
        if "你是独立的读者问题审核员" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            assert set(packet)=={"articles","question","sources"}
            assert all(set(row) in ({"article","goal"},{"article","goal","checks"}) for row in packet["articles"])
            assert not any(token in prompt for token in ("_blocks","verified","prediction","self_check","int alloc(void)"))
            refs={}
            for key,source in packet["sources"].items():
                assert set(source)=={"article","text"}
                refs[source["article"]]=key
            if len(refs)==2:
                assert "联合评估" in prompt
                return dict(label="partial",reason="两篇都只解释了常量返回。",gap="没有对照外部状态变化。",refs=list(refs.values()))
            assert "单篇评估" in prompt
            result=dict(label="sufficient",reason="函数体给出了返回依据。",gap="",refs=list(refs.values()))
            if "checks" in packet["articles"][0] and not getattr(self.server,"omit_checks",False):
                result["checks"]={k:result["refs"] for k in packet["articles"][0]["checks"]}
                result["refs"]=[]
            return result
        if "独立盲读" in prompt and "输出格式遵循以下 JSON Schema" in prompt:
            assert "再次调用会发生变化吗？" in prompt
            assert not any(token in prompt for token in ("int alloc(void)", "仍然得到相同的整数六十四",
                           "followups", "callback_ctx", "reading_goal", "_blocks"))
            return dict(prediction="调用结果相同",reason="函数直接返回常量",questions=[],
                        transfer=dict(judgment="open",case="只看调用次数变多",reasoning="每次返回固定常量",
                                      observation="检查函数调用次数",quote="直接返回固定的整数六十四"))
        if "你是书稿语义差异审核员" in prompt:
            content=json.loads(prompt)[-1]["content"]
            packet=json.loads(content[0]["text"] if isinstance(content,list) else content)
            if "two" in packet["readers"]:
                assert packet["handoff"]["two"]=="one#claim"
            if getattr(self.server,"malformed",False) or (
                    getattr(self.server,"recover",False) and "retry" not in packet):
                return {"unexpected":"missing points"}
            result={}
            for name,point in packet["points"].items():
                assert set(packet["response_shape"]["points"][name]["links"])==set(packet["readers"])
                links={k:dict(relation="uses",reference="recap",reason="后文也解释返回值。")
                       for k,body in packet["readers"].items()}
                if getattr(self.server,"selective",False) and "two" in links:
                    links["two"].update(relation="independent",reason="本篇只依赖原函数返回值，不涉及有无入参。")
                result[name]=dict(kind=getattr(self.server,"kind","changed"),reason="核对调用条件与结论。",links=links)
            return dict(points=result)
        if "你是书稿技术复审员" in prompt:
            assert "int alloc(void) { return 64; }" in prompt
            content=json.loads(prompt)[-1]["content"]
            evidence=json.loads(content[0]["text"] if isinstance(content,list) else content)
            if evidence["article"].endswith("/two"):
                assert evidence["prerequisites"]["recaps"]["one"] == fixture.ANSWER
                assert evidence["recheck_upstream"]["one"]["recap"] == fixture.ANSWER
            if self.server.quote=="int alloc(void) { return 64; }":
                return dict(label=self.server.verdict, reference="L1",reason="函数体直接返回六十四。")
            return dict(label=self.server.verdict, line="L1", quote=self.server.quote,
                        reason="函数体直接返回六十四，与正文说明一致。")
        return super().reply(prompt)


def check(tmp, server):
    cwd = tmp / "checkout"
    root = cwd / ".latte/code2book/book"
    binary = fixture.ROOT / "target/debug/latte-agent"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    env = dict(os.environ, LATTE_HOME=str(tmp / "home"), NO_PROXY="127.0.0.1,localhost")
    env.pop("LATTE_AGENT_MEMORY_CONFIG", None)
    env.pop("LATTE_BOOK_MEMORY_AUTO", None)
    def api(path, body=None, reject=False):
        req = urllib.request.Request(f"http://127.0.0.1:{port}/api/books/"+path,
            data=json.dumps(body).encode() if body is not None else None,
            headers={"content-type":"application/json"})
        try:
            r = json.load(client.open(req, timeout=15))
        except HTTPError as error:
            reason = error.read().decode()
            if reject and error.code == 400:
                return reason
            raise AssertionError(reason)
        assert not reject, r
        return r

    def states():
        return [r["state"] for r in api("book/lifecycle")["lessons"]]

    def session():
        p = subprocess.Popen([binary,"ui","--port",str(port),"--static-dir",tmp/"static",
            "--models-config",tmp/"models.toml","--agents-config",tmp/"agents.toml",
            "--model-id","deepseek-v4-flash"],cwd=cwd,env=env,stdout=subprocess.DEVNULL,stderr=subprocess.STDOUT)
        for _ in range(90):
            try:
                if api("memory-policy"):
                    return p
            except OSError:
                time.sleep(.15)
        p.terminate()
        raise AssertionError("UI startup failed")

    (tmp / "static").mkdir()
    p = session()
    try:
        assert states() == ["explained"]*3
        policy = {"default":False,"workflows":{"manual_publish":True,"code2book_write_article":False}}
        assert api("memory-policy",policy)["policy"] == policy
        url = "book/manuscript/ch/one"
        req=dict(action="source_inventory",revision=json.loads((root/"outline.json").read_text())["revision"])
        assert "版本" in api(url+"/review",dict(req,revision="old"),True)
        inventory=api(url+"/review",req)
        assert inventory["supplied"] and inventory["parsed"], inventory
        assert any(row["priority"]["level"]=="core" for row in inventory["rows"])
        assert any(r["at"]=="a.c:1" and "return 64" in r["code"] and r.get("annotation") for r in inventory["rows"]),inventory
        assert api(url+"/review",req)==inventory
        claims=dict(req,action="check_source_claims",model="deepseek-v4-flash",snapshot=inventory["claim_snapshot"])
        server.claim="explained"
        checked=api(url+"/review",claims)
        assert all(r["claim"]["finding"]["label"]=="explained" for r in checked["rows"][:3])
        assert "刷新" in api(url+"/review",claims,True)
        claims.update(snapshot=checked["claim_snapshot"],fact=checked["rows"][0]["id"])
        server.claim="invented"
        assert "引文" in api(url+"/review",claims,True)
        assert api(url+"/review",req)==checked
        server.claim="deferred"
        assert "后文" in api(url+"/review",claims,True)
        server.claim="wrong"
        regraded=api(url+"/review",claims)
        assert regraded["rows"][0]["claim"]["disagreement"]
        assert regraded["rows"][1:]==checked["rows"][1:]
        assert api(url+"/review",req)==regraded
        def exam_token():
            def sha(value):
                return hashlib.sha256(json.dumps(value,ensure_ascii=False,separators=(",",":")).encode()).hexdigest()
            raw=(root/"published/ch/one.json").read_bytes()
            d=json.loads(raw)
            md=(cwd/"docs/books/book/chapters/ch/one.md").read_bytes()
            version=hashlib.sha256(raw).hexdigest()+":"+hashlib.sha256(md).hexdigest()
            sections={k:d[k] for k in ("introduction","explanation","example_input","example_reason","example_result","recap") if d.get(k)}
            for i,(term,definition) in enumerate(d["terms"].items(),1):
                sections["term"+str(i)]=term+" · "+definition
            page=dict(title="读懂返回值one",question="函数返回多少？",sections=dict(sorted(sections.items())),exercise=d["self_check"])
            data=dict(page=page,reference=d["answer"],rubric=dict(retell=page["question"],exercise=page["exercise"]))
            stamp=sha(["teach-back-v1","book/ch/one",version,data])
            saved=root/"comprehension/ch/one.json"
            return sha([stamp,json.loads(saved.read_text()) if saved.exists() else None])
        server.roles=[]
        exam=dict(action="check_comprehension",snapshot=exam_token(),model="deepseek-v4-flash",teacher="deepseek-v4-flash")
        server.exam_ref="explanation"
        server.short_answer=True
        assert api(url+"/review",exam)["status"]=="pass"
        assert not server.short_answer
        assert "刷新" in api(url+"/review",exam,True)
        saved_exam=exam_token()
        server.exam_ref="retry"
        assert api(url+"/review",dict(exam,snapshot=saved_exam,regrade=True))["status"]=="pass"
        assert server.roles==["novice","teacher","teacher","teacher"]
        server.exam_ref="answer"
        assert "正文以外" in api(url+"/review",dict(exam,snapshot=saved_exam),True)
        assert exam_token()==saved_exam and server.roles==["novice","teacher","teacher","teacher","novice","teacher","teacher"]
        if getattr(server,"reader_plan",False):
            ledger=root/"reader-plans/ch/one/0.json"
            def token():
                encoded=json.dumps(json.loads(ledger.read_text()),ensure_ascii=False,separators=(",",":"))
                return hashlib.sha256(encoded.encode()).hexdigest()
            def verify(target,quote,stale=False):
                raw=(root/f"published/ch/{target}.json").read_bytes()
                return dict(action="review_answer",question=0,target=target,quote=quote,
                            snapshot=token(),version="obsolete" if stale else hashlib.sha256(raw).hexdigest())
            def assess(target):
                read=json.loads((root/"published/ch/one.json").read_text())["_blocks"]["teaching"]["blind_read"]
                revision=json.loads((root/"outline.json").read_text())["revision"]
                versions=[[k,verify(k,"")["version"],"函数返回多少？"] for k in ("two","three") if target in (None,k)]
                breakdown=json.loads(ledger.read_text()).get("breakdown")
                if breakdown:
                    for row in versions:
                        row.append(breakdown["tasks"][row[0]])
                scope=["assessment-v1",revision,"book/ch/one",read,0,target,versions]
                raw=json.dumps(scope,ensure_ascii=False,separators=(",",":")).encode()
                return dict(action="assess_answer",model="deepseek-v4-flash",question=0,
                            target=target,snapshot=hashlib.sha256(raw).hexdigest())
            before_plan=ledger.read_bytes()
            assert "刷新" in api(url+"/review",dict(assess("two"),snapshot="old"),True)
            two=api(url+"/review",assess("two"))
            assert two["label"]=="sufficient" and two["quotes"][0]["text"]==fixture.ANSWER,two
            assert "刷新" in api(url+"/review",assess(None),True)
            assert api(url+"/review",assess("three"))["label"]=="sufficient"
            joint=api(url+"/review",assess(None))
            assert joint["label"]=="partial" and joint["gap"] and len(joint["quotes"])==2
            assert ledger.read_bytes()==before_plan
            split=dict(action="split_question",question=0,snapshot=token(),model="deepseek-v4-flash")
            old=assess("two")
            assert api(url+"/review",split)["saved"]
            assert "变化" in api(url+"/review",split,True)
            assert "刷新" in api(url+"/review",old,True)
            audit=dict(action="audit_source",target="two",model=split["model"],snapshot=token(),question=0)
            server.fact_label="unsure"
            server.fact_line=2
            assert "范围外" in api(url+"/review",audit,True)
            server.fact_line=1
            assert api(url+"/review",audit)["items"]["two#claim"]["label"]=="unsure"
            assert "变化" in api(url+"/review",audit,True)
            assert "变化" in api(url+"/review",assess("two"),True)
            before=ledger.read_bytes()
            revise=dict(audit,action="revise_check",check="two#claim",snapshot=token())
            draft=api(url+"/review",revise)
            assert ledger.read_bytes()==before
            assert "不属于" in api(url+"/review",dict(revise,check="three#claim"),True)
            assert "仅能" in api(url+"/review",dict(revise,draft=dict(draft,basis="替换")),True)
            assert "未保存" in api(url+"/review",dict(revise,draft=draft),True)
            assert ledger.read_bytes()==before
            server.fact_label="supported"
            assert api(url+"/review",dict(revise,draft=draft))["items"]["two#claim"]["label"]=="supported"
            changed=json.loads(ledger.read_text())["breakdown"]["tasks"]
            original=json.loads(before)["breakdown"]["tasks"]
            assert changed["three"]==original["three"]
            assert changed["two"]["two#claim"]==dict(draft,basis=original["two"]["two#claim"]["basis"])
            assert "变化" in api(url+"/review",dict(revise,draft=draft),True)
            assert api(url+"/review",dict(audit,snapshot=token()))["items"]["two#claim"]["quotes"][0]["text"]=="int alloc(void) { return 64; }"
            server.omit_checks=True
            assert "逐项" in api(url+"/review",assess("two"),True)
            server.omit_checks=False
            result=api(url+"/review",assess("two"))
            assert list(result["checks"])==["two#claim"]
            proof=verify("two",fixture.ANSWER)
            assert "连续原文" in api(url+"/review",verify("two","这段引文根本不存在。"),True)
            assert "最新有效" in api(url+"/review",verify("two",fixture.ANSWER,True),True)
            assert api(url+"/review",proof)["saved"]
            assert "人工核验" in api(url+"/review",dict(split,snapshot=token()),True)
            assert "人工核验" in api(url+"/review",dict(revise,snapshot=token(),draft=draft),True)
            assert "计划已变化" in api(url+"/review",proof,True)
            assert api(url+"/review",verify("three",fixture.ANSWER))["saved"]
            assert set(json.loads(ledger.read_text())["answers"])=={"two","three"}
            assert api(url+"/review",verify("two",""))["saved"]
            assert set(json.loads(ledger.read_text())["answers"])=={"three"}
            assert states()==["explained"]*3
        server.exam_ref="explanation"
        server.needs_edit=True
        server.patch=dict(replacement="返回语句直接交回整数六十四，每次调用结果都相同。",question="如果调用三次会怎样？",answer="新题答案专用，仍得到六十四。")
        bad=api(url+"/review",dict(exam,snapshot=exam_token()))
        assert bad["status"]=="revise"
        history=dict(action="comprehension_history",snapshot=exam_token())
        assert "刷新" in api(url+"/review",dict(history,snapshot=saved_exam),True)
        rows=api(url+"/review",history)
        assert len(rows)==1 and rows[0]["same"] and "stamp" not in rows[0],rows
        assert any(c["label"]=="pass" and c["next"]=="revise" for c in rows[0]["checks"])
        archived=next((root/"comprehension-history/ch/one").glob("*.json"))
        content=archived.read_bytes()
        archived.write_bytes(content.replace(b'"pass"', b'"unsure"'))
        assert "摘要" in api(url+"/review",history,True)
        archived.write_bytes(content)
        def repair(step,fail=False,**args):
            return api(url+"/review",dict(exam,action="repair_comprehension",snapshot=exam_token(),step=step,**args),fail)
        source_item=regraded["rows"][0]["id"]
        assert "核验记录" in repair("source",True,item=source_item,claim_snapshot="old")
        assert repair("source",item=source_item,field="recap",claim_snapshot=regraded["claim_snapshot"])["saved"]
        pinned=json.loads((root/"comprehension/ch/one.json").read_text())["repair"]
        assert pinned["field"]=="example_result" and pinned["origin"]["id"]==source_item
        assert pinned["origin"]["claim"]["finding"]["label"]=="wrong"
        server.claim="explained"
        api(url+"/review",dict(claims,snapshot=regraded["claim_snapshot"]))
        assert "修订依据" in repair("confirm",True)
        assert "问题项" in repair("suggest",True,item="retell",field="recap")
        assert repair("suggest",item="retell",field="explanation")["saved"]
        grouped=json.loads((root/"comprehension/ch/one.json").read_text())["repair"]
        assert grouped["related"] == ["exercise"]
        assert any(row["repair"] for row in api(url+"/review",dict(history,snapshot=exam_token())))
        assert "均通过" in repair("confirm",True)
        assert "重复" in repair("retest",True,draft=dict(server.patch,question=bad["exercise"]))
        assert repair("retest",draft=server.patch)["saved"]
        assert "均通过" in repair("confirm",True)
        previous=exam_token()
        for server.route in ("reread","manual"):
            advice=repair("iterate")
            assert not advice["saved"] and advice["advice"]["route"]==server.route
            assert exam_token()==previous
        server.route="bridge"
        updated=repair("iterate")
        assert updated["snapshot"]==exam_token()!=previous
        plan=json.loads((root/"comprehension/ch/one.json").read_text())["repair"]
        assert not plan["trials"] and not plan.get("audit")
        assert plan["iteration"]["target"]=="two"
        assert plan["edit"]["answer"]==server.patch["answer"] and plan["edit"]["question"]==server.patch["question"]
        assert "先完成" in repair("iterate",True)
        server.patch=plan["edit"]
        server.needs_edit=False
        server.roles=[]
        frozen=exam_token()
        assert repair("retest",draft=server.patch)["saved"]
        assert server.roles.count("teacher")==server.roles.count("novice")==2
        assert "已通过" in repair("iterate",True)
        prior=api(url+"/review",dict(history,snapshot=exam_token()))
        assert any(row["retest"] and row["retest"]["trials"][0]["status"]=="revise" for row in prior)
        assert "刷新" in api(url+"/review",dict(exam,action="repair_comprehension",snapshot=frozen,step="confirm"),True)
        assert "技术事实" in repair("confirm",True)
        server.audit="invalid"
        before_audit=exam_token()
        assert "不存在" in repair("audit",True)
        assert before_audit==exam_token()
        for verdict in ("conflict","unsure"):
            server.audit=verdict
            assert repair("audit")["saved"]
            assert "技术事实" in repair("confirm",True)
            assert "人工核对" in repair("resolve_conflict",True)
        server.audit="overwrite"
        prior_token=exam_token()
        assert "范围" in repair("audit",True)
        assert exam_token()==prior_token
        server.audit="partial"
        assert repair("audit")["saved"] and server.audit=="supported"
        assert "技术事实" in repair("confirm",True)
        server.audit="body"
        assert repair("audit")["saved"]
        server.fixed=dict(server.patch,replacement=server.patch["replacement"].replace("返回语句","这个函数的返回语句"))
        before_fix=exam_token()
        server.roles=[]
        assert "技术复审未通过" in repair("resolve_conflict",True)
        assert not server.roles and exam_token()==before_fix
        server.audit="supported"
        server.needs_edit=True
        assert "复测未通过" in repair("resolve_conflict",True)
        assert exam_token()==before_fix
        server.needs_edit=False
        server.roles=[]
        assert repair("resolve_conflict")["saved"]
        assert server.roles.count("teacher")==server.roles.count("novice")==2
        fixed=json.loads((root/"comprehension/ch/one.json").read_text())["repair"]
        assert fixed["edit"]==server.fixed and fixed["iteration"]["route"]=="technical"
        assert fixed["iteration"]["target"]=="two" and fixed["audit"]
        assert all(t["status"]=="pass" for t in fixed["trials"])
        assert "已通过" in repair("resolve_conflict",True)
        server.patch=server.fixed
        server.audit="retry"
        assert repair("audit")["saved"]
        assert server.audit=="supported"
        assert "开场" in repair("rephrase_opening",True)
        assert "开场" in repair("align_opening",True)
        assert "开场" in repair("pair_opening",True)
        assert repair("pedagogy")["saved"]
        assert "教学试读" in repair("confirm",True)
        previous_review=exam_token()
        server.bad_focus=True
        assert "主线" in repair("pedagogy",True)
        assert exam_token()==previous_review
        server.bad_focus=False
        server.taught=dict(server.fixed,replacement=server.fixed["replacement"].replace("返回语句","最后一行代码"))
        server.clear=False
        server.audit="unsure"
        assert "技术复审未通过" in repair("resolve_teaching",True)
        assert exam_token()==previous_review
        server.audit="supported"
        preview=repair("resolve_teaching")
        assert not preview["saved"] and preview["preview"]==server.taught["replacement"]
        assert preview["issues"][0]["kind"]=="focus" and exam_token()==previous_review
        server.clear=True
        assert repair("resolve_teaching")["saved"]
        taught=json.loads((root/"comprehension/ch/one.json").read_text())["repair"]
        assert taught["edit"]==server.taught and taught["iteration"]["route"]=="teaching"
        assert all(t["status"]=="pass" for t in taught["trials"]) and taught["audit"]
        assert "教学试读已通过" in repair("resolve_teaching",True)
        answer=taught["pedagogy"]["answers"][0]["answer"]
        assert answer["quote"]==server.taught["replacement"] and answer["label"]=="pass"
        server.missing_answer=True
        assert repair("pedagogy")["saved"]
        assert "教学试读" in repair("confirm",True)
        assert "核对后文解答" in repair("resolve_teaching",True)
        server.missing_answer=False
        changed=dict(server.patch,replacement=server.patch["replacement"].replace("这个函数","该函数"))
        assert changed!=server.patch and repair("retest",draft=changed)["saved"]
        assert "pedagogy" not in json.loads((root/"comprehension/ch/one.json").read_text())["repair"]
        assert repair("retest",draft=server.patch)["saved"]
        assert repair("pedagogy")["saved"]
        assert repair("retest",draft=server.patch)["saved"]
        assert "技术事实" in repair("confirm",True)
        assert repair("audit")["saved"]
        assert "教学试读" in repair("confirm",True)
        ack={"acknowledge_pedagogy":True}
        assert repair("confirm",draft=ack)["staged"]
        assert "已有人工修订" in repair("confirm",True,draft=ack)
        assert api(url)["revision"]["markdown"].count(server.patch["replacement"])==1
        assert server.patch["replacement"] not in api(url)["original"]
        saved = api(url)
        rev = saved["revision"]
        before = saved["original"]
        page=cwd/"docs/books/book/chapters/ch/one.md"
        page.write_text(before+"unreviewed")
        stale=api(url+"/review",req)
        assert stale["stale"] and "claim_snapshot" not in stale and not any("claim" in r or "annotation" in r for r in stale["rows"])
        assert states()[0]=="invalid"
        page.write_text(before)
        first = before.split("<!-- latte:block introduction -->\n")[1].split("\n")[0]
        rev["markdown"] = before.replace(first,"源码被改",1).replace("return 64;", "return 99;")
        rev = api(url,rev)["revision"]
        def review(key,rev,reject=False):
            return api(f"book/manuscript/ch/{key}/review",dict(action="review",model="deepseek-v4-flash",
                base=rev["base"],version=rev["version"]),reject)
        def publish(key,rev,token,reject=False):
            return api(f"book/manuscript/ch/{key}/review",dict(action="publish",token=token,
                base=rev["base"],version=rev["version"]),reject)
        assert "标记" in review("one",rev,True)
        rev["markdown"]=before.replace(first,fixture.NEW_OPENING,1)
        rev["status"]="accepted"
        rev=api(url,rev)["revision"]
        assert states()==["explained"]*3
        assert api(url)["original"]==before
        publish("one",rev,"forged",True)
        server.verdict="unsure"
        server.quote="未定位"
        assert not review("one",rev)["token"]
        server.verdict="clear"
        assert "引证" in review("one",rev,True)
        server.quote="int alloc(void) { return 64; }"
        token=review("one",rev)["token"]
        rev["note"]="已核对原文"
        rev=api(url,rev)["revision"]
        publish("one",rev,token,True)
        result=review("one",rev)
        assert result["verdict"]["quote"]==server.quote
        assert not result["local"]
        assert result["changes"]==[dict(field="introduction",before=first,after=fixture.NEW_OPENING)]
        assert set(result["impact"])=={"two","three"},result
        assert api(url)["original"]==before
        p.terminate()
        p.wait(timeout=10)
        p=session()
        assert api("memory-policy")["policy"]==policy
        response=publish("one",rev,result["token"])
        assert set(response["pending"])=={"two","three"},response
        assert states()==["confirmed","invalid","invalid"]
        assert "blind_read" not in json.loads((root/"published/ch/one.json").read_text())["_blocks"]["teaching"]
        receipt=root/"published/ch/one.json"
        frozen=(receipt.read_bytes(),page.read_bytes())
        stamp=":".join(hashlib.sha256(raw).hexdigest() for raw in frozen)
        query=dict(action="blind_read",model="deepseek-v4-flash",snapshot=stamp)
        assert "刷新" in api(url+"/review",dict(query,snapshot="stale"),True)
        page.write_bytes(frozen[1]+b"stale")
        assert "刷新" in api(url+"/review",query,True)
        page.write_bytes(frozen[1])
        reading=api(url+"/review",query)
        assert reading["supplemental"] and reading["prediction"]=="调用结果相同"
        assert json.loads((root/"readings/ch/one.json").read_text())==reading
        assert (receipt.read_bytes(),page.read_bytes())==frozen
        assert "刷新" in api(url+"/review",query,True)
        assert states()==["confirmed","invalid","invalid"]
        assert fixture.NEW_OPENING in api(url)["original"]
        pages=cwd/"docs/books/book/chapters/ch"
        assert fixture.NEW_OPENING in (pages/"one.html").read_text()
        publish("one",rev,result["token"],True)
        with sqlite3.connect(tomllib.loads((cwd/".latte/memory.toml").read_text())["backend"]["path"]) as store:
            rows=dict(store.execute("SELECT id,body FROM memories"))
            assert "人工确认" in rows["one"] and "已失效" in rows["two"] and "已失效" in rows["three"],rows
        for key in ["three","two","three"]:
            target="book/manuscript/ch/"+key
            child=api(target)["revision"]
            child=api(target,child)["revision"]
            if key=="three" and states()[1]=="invalid":
                assert "上游" in review(key,child,True)
                continue
            final=publish(key,child,review(key,child)["token"])
        assert "已重新导出" in final["edition"],final
        assert states()==["confirmed"]*3
        assert json.loads((root/"rechecks.json").read_text())=={}
        # Re-confirming an unchanged page and updating an exercise must not
        # expire other articles or rewrite their approval receipts.
        downstream=[root/"published/ch"/f"{k}.json" for k in ("two","three")]
        saved_receipts=[f.read_bytes() for f in downstream]
        for field in (None, "self_check", "answer"):
            edit=api(url)["revision"]
            if field:
                pattern=f"<!-- latte:block {field} -->\n"
                left,right=edit["markdown"].split(pattern,1)
                text,end=right.split("\n<!-- latte:end -->",1)
                edit["markdown"]=left+pattern+text.replace("再次调用", "再调用一次").replace("仍然得到","依旧得到")+"\n<!-- latte:end -->"+end
            edit=api(url,edit)["revision"]
            report=review("one",edit)
            assert report["local"] and not report["impact"],report
            assert [d["field"] for d in report["changes"]]==([field] if field else [])
            published=publish("one",edit,report["token"])
            assert not published["pending"] and "已重新导出" in published["edition"],published
            assert states()==["confirmed"]*3
            assert [f.read_bytes() for f in downstream]==saved_receipts
        # Pure wording changes preserve all previously validated downstream pages.
        server.kind="equivalent"
        edit=api(url)["revision"]
        polished=fixture.NEW_OPENING.replace("拿到","得到")
        edit["markdown"]=edit["markdown"].replace(fixture.NEW_OPENING,polished)
        edit=api(url,edit)["revision"]
        server.malformed=True
        failed=review("one",edit)
        assert failed["comparison"]["diagnostic"]=="语义审核未返回 points 对象"
        assert not failed["comparison"]["exempt"] and set(failed["impact"])=={"two","three"}
        assert failed["comparison"]["retry_reason"]==failed["comparison"]["diagnostic"]
        server.malformed=False
        server.recover=True
        report=review("one",edit)
        server.recover=False
        assert report["comparison"]["retry_reason"]=="语义审核未返回 points 对象"
        assert "diagnostic" not in report["comparison"]
        assert not report["local"] and not report["impact"],report
        assert report["comparison"]["points"]["introduction.1"]["kind"]=="equivalent",report
        assert "two" in report["comparison"]["exempt"]
        assert not publish("one",edit,report["token"])["pending"]
        assert states()==["confirmed"]*3
        assert [f.read_bytes() for f in downstream]==saved_receipts
        # A concurrent body edit must never inherit the exercise exemption.
        edit=api(url)["revision"]
        edit["markdown"]=edit["markdown"].replace(polished,first).replace("依旧得到","仍然得到")
        edit=api(url,edit)["revision"]
        report=review("one",edit)
        assert not report["local"] and set(report["impact"])=={"two","three"},report
        assert report["comparison"]["points"]["introduction.1"]["kind"]=="unsure",report
        assert {d["field"] for d in report["changes"]}=={"introduction","answer"}
        # A fresh comparison supersedes the earlier proof. Article three also
        # consumes one via a frozen memory, independently of article two.
        server.kind="changed"
        server.selective=True
        scoped=review("one",edit)
        assert scoped["comparison"]["exempt"]==["two"],scoped
        assert set(scoped["impact"])=={"three"},scoped
        publish("one",edit,report["token"],True)
        assert set(publish("one",edit,scoped["token"])["pending"])=={"three"}
        assert states()==["confirmed","confirmed","invalid"]
        print("PASS restart, proof, stale edits, publication, rechecks, local exercises and mixed edits")
    finally:
        p.terminate()
        p.wait(timeout=10)


if __name__=="__main__":
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1",0),Editor) as server:
        server.memory="enabled"
        server.reader_plan=True
        threading.Thread(target=server.serve_forever,daemon=True).start()
        try:
            fixture.run(Path(tmp),server)
            check(Path(tmp),server)
        finally:
            server.shutdown()
