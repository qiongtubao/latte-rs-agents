// Markdown → HTML 渲染器（聊天气泡 / ask 卡片文档 / 工具面板文档共用）。
//
// 安全口径与旧版自研渲染器一致：模型输出不可信，markdown-it 以
// `html: false` 运行 —— 任何原始 HTML 一律转义，不存在注入面。
// 链接只放行 http(s) 并强制 noopener；mermaid 源码先进
// `<div class="mermaid">` 占位，真正的 SVG 渲染在 codeblock.ts 的
// enhanceRenderedMarkdown 里懒加载完成（mermaid 以 securityLevel
// "strict" 运行，标签经 DOMPurify 消毒）。
//
// 相对 markdown-it 默认行为的定制：
//   - 标题级别 +2（# → h3），气泡内标题不宜比正文大太多；
//   - 围栏代码块用 highlight.js（common 语言子集）上色，未知语言
//     回退为纯转义文本；```mermaid 输出占位 div；
//   - 任务列表（- [ ] / - [x]）经 markdown-it-task-lists。

import MarkdownIt, { type RendererRule } from "markdown-it";
// @ts-expect-error 插件无类型定义
import taskLists from "markdown-it-task-lists";
import texmath from "markdown-it-texmath";
import container from "markdown-it-container";
import footnote from "markdown-it-footnote";
import deflist from "markdown-it-deflist";
import katex from "katex";
import hljs from "highlight.js/lib/common";

/** 本地相对路径（非 http(s)/绝对/data:/blob:）：图片打到 /api/doc-asset，
 *  .md 文档链接走 UI 内嵌预览。 */
function isLocalPath(src: string): boolean {
  return !/^(https?:)?\/\//i.test(src) && !/^(data|blob|file):/i.test(src) && !src.startsWith("/") && src.trim() !== "";
}

/** 本地 .md 链接：交给前端 doc viewer 内嵌预览（href 置空防跳转）。 */
function isLocalMarkdown(src: string): boolean {
  return isLocalPath(src) && /\.md(?:[#?].*)?$/i.test(src);
}

/** 本地图片链接（png/jpg/svg/webp/gif）：图片点击弹窗预览，防止外跳 404。 */
function isLocalImage(src: string): boolean {
  return isLocalPath(src) && /\.(png|jpe?g|gif|webp|svg)(?:[#?].*)?$/i.test(src);
}

/** 渲染环境：baseDir = 当前文档所在目录（相对 cwd），用于解析文档内的相对链接。 */
export interface RenderOptions {
  baseDir?: string;
}

/** 把文档内的本地相对路径解析成相对 cwd 的规范路径：
 *  去掉 #fragment / ?query（服务端按 `.md` 结尾校验），拼上 baseDir，
 *  折叠 `.` / `..`。越过根的 `..` 原样保留，交给服务端白名单拒绝。
 *  例：baseDir="docs/learn"，"../guide/c.md#x" → "docs/guide/c.md"。 */
export function resolveDocPath(href: string, baseDir?: string): string {
  const path = href.replace(/[#?].*$/, "");
  let decoded = path;
  try { decoded = decodeURI(path); } catch { /* 非法转义按原文 */ }
  const joined = baseDir ? `${baseDir.replace(/\/+$/, "")}/${decoded}` : decoded;
  const out: string[] = [];
  for (const seg of joined.split("/")) {
    if (seg === "" || seg === ".") continue;
    if (seg === ".." && out.length > 0 && out[out.length - 1] !== "..") out.pop();
    else out.push(seg);
  }
  return out.join("/");
}

/** 取路径所在目录（"docs/learn/a.md" → "docs/learn"）。 */
export function docDirname(path: string): string {
  const i = path.lastIndexOf("/");
  return i < 0 ? "" : path.slice(0, i);
}

const envBaseDir = (env: unknown): string | undefined =>
  (env as RenderOptions | undefined)?.baseDir || undefined;
const md = new MarkdownIt({
  html: false,
  linkify: false,
  typographer: false,
});
md.use(taskLists, { label: true, labelAfter: true });
md.use(texmath, { engine: katex, delimiters: "dollars" });
md.use(footnote);
md.use(deflist);

// code2book stores review addresses around editable paragraphs. Only unwrap
// complete pairs in top-level prose, after fences and code have been parsed.
const articleStart = /^<!-- latte:block (?:introduction|terms\.[a-f0-9]{64}|example_input|example_reason|example_result|explanation|recap|self_check|answer) -->\n/;
const articleEnd = "\n<!-- latte:end -->";
md.core.ruler.before("inline", "latte_article_blocks", ({ tokens }) => {
  let start = -1;
  for (let i = 0; i < tokens.length; i++) {
    const token = tokens[i];
    if (token.type === "paragraph_open" || token.type === "paragraph_close") continue;
    if (token.type !== "inline" || token.level !== 1) {
      start = -1;
      continue;
    }
    if (articleStart.test(token.content)) start = i;
    if (start >= 0 && token.content.endsWith(articleEnd)) {
      tokens[start].content = tokens[start].content.replace(articleStart, "");
      token.content = token.content.slice(0, -articleEnd.length);
      start = -1;
    }
  }
});

// ::: details [标题] … ::: —— 安全的折叠块语法（html:false 下 <details>
// 原样转义，容器语法由渲染器自己产出标签，无注入面）。
md.use(container, "details", {
  validate: (info: string) => /^details(\s+.*)?$/.test(info.trim()),
  render: (tokens: { info: string; nesting: number }[], idx: number) => {
    const token = tokens[idx];
    if (token.nesting !== 1) return "</details>\n";
    const title = token.info.trim().replace(/^details\s*/, "").trim();
    return `<details class="md-details"><summary>${md.utils.escapeHtml(title || "展开详情")}</summary>\n`;
  },
});

// 标题降两级：# → h3、## → h4 …（封顶 h6）。
const shiftHeading = (delta: number): RendererRule => (tokens, idx, options, _env, self) => {
  const token = tokens[idx];
  const level = Math.min(Number(token.tag.slice(1)) + delta, 6);
  token.tag = `h${level}`;
  return self.renderToken(tokens, idx, options);
};
md.renderer.rules.heading_open = shiftHeading(2);
md.renderer.rules.heading_close = shiftHeading(2);

// 外部链接新窗口打开且不带 opener。markdown-it 内置 validateLink
// 已拒绝 javascript: 等协议（按原文输出），这里只需补 http(s) 属性。
const defaultLinkOpen: RendererRule =
  md.renderer.rules.link_open ??
  ((tokens, idx, options, _env, self) => self.renderToken(tokens, idx, options));
md.renderer.rules.link_open = (tokens, idx, options, env, self) => {
  const token = tokens[idx];
  const href = String(token.attrGet("href") ?? "");
  if (/^https?:\/\//i.test(href)) {
    token.attrSet("target", "_blank");
    token.attrSet("rel", "noopener noreferrer");
  } else if (isLocalMarkdown(href)) {
    // 本地 md 文档：标记为 doc-link，点击由 doc_viewer 打开内嵌预览。
    token.attrSet("href", "#");
    token.attrSet("class", "doc-link");
    // 相对当前文档目录解析（嵌套文档里的 `b.md` / `../x/c.md`），去掉 #fragment。
    token.attrSet("data-doc-path", resolveDocPath(href, envBaseDir(env)));
  } else if (isLocalImage(href)) {
    // 本地图片链接：标记为 img-link，指向 doc-asset 并支持前端预览，防止跳出 404。
    const assetUrl = `/api/doc-asset?path=${encodeURIComponent(resolveDocPath(href, envBaseDir(env)))}`;
    token.attrSet("href", assetUrl);
    token.attrSet("class", "img-link");
    token.attrSet("data-img-src", assetUrl);
  }
  return defaultLinkOpen(tokens, idx, options, env, self);
};

// 图片：本地相对路径改走受控只读路由 /api/doc-asset（服务端白名单目录），
// 否则在 UI 源站上 404。
md.renderer.rules.image = (tokens, idx, options, env, self) => {
  const token = tokens[idx];
  const src = String(token.attrGet("src") ?? "");
  if (isLocalPath(src) && !isLocalMarkdown(src)) {
    token.attrSet("src", `/api/doc-asset?path=${encodeURIComponent(resolveDocPath(src, envBaseDir(env)))}`);
    token.attrSet("loading", "lazy");
  }
  // alt 需从子 token 重新渲染纯文本（对齐 markdown-it 默认 image 规则）。
  const altIdx = token.attrIndex("alt");
  if (altIdx >= 0 && token.attrs) {
    token.attrs[altIdx][1] = self.renderInlineAsText(token.children ?? [], options, env);
  }
  return self.renderToken(tokens, idx, options);
};

// 围栏代码块：mermaid → 占位 div（后处理渲染 SVG）；已注册语言 →
// hljs 高亮；其余 → 纯转义。class 保持 `language-xxx`，codeblock.ts
// 的工具条靠它识别语言/路径。
md.renderer.rules.fence = (tokens, idx) => {
  const token = tokens[idx];
  const info = token.info.trim();
  const lang = info.split(/\s+/g)[0] ?? "";

  if (lang === "mermaid") {
    return `<div class="mermaid">${md.utils.escapeHtml(token.content)}</div>\n`;
  }

  let inner: string;
  let highlighted = false;
  if (lang && hljs.getLanguage(lang)) {
    try {
      inner = hljs.highlight(token.content, { language: lang, ignoreIllegals: true }).value;
      highlighted = true;
    } catch {
      inner = md.utils.escapeHtml(token.content);
    }
  } else {
    inner = md.utils.escapeHtml(token.content);
  }

  const cls = `${highlighted ? "hljs " : ""}${lang ? `language-${lang}` : ""}`;
  return `<pre><code${cls ? ` class="${cls}"` : ""}>${inner}</code></pre>\n`;
};

/** 修复「```markdown 块里嵌套 ``` 代码块」：CommonMark 下内层同长度的
 *  ``` 会提前关闭外层，后半截文档掉出代码块、整体错乱。模型输出 md 示例时
 *  几乎总这么写。这里只处理 info 为 md/markdown 的外层围栏：在其内部按
 *  「带 info 的围栏 = 开、裸围栏 = 关」配对计深度，深度归零时的裸围栏才是
 *  外层结束；然后把外层围栏加长到比内部最长的还长，交给 markdown-it 正常解析。
 *  找不到匹配的外层结束时原样保留（不臆造结构）。 */
export function repairNestedMarkdownFences(text: string): string {
  const lines = text.split("\n");
  const fenceRe = /^( {0,3})(`{3,}|~{3,})\s*(.*)$/;
  for (let i = 0; i < lines.length; i++) {
    const open = fenceRe.exec(lines[i]);
    if (!open) continue;
    const [, indent, fence, info] = open;
    const ch = fence[0];
    if (!/^(md|markdown)\b/i.test(info.trim())) {
      // 普通围栏：跳到它的结束，避免把其内容当成外层候选。
      for (let j = i + 1; j < lines.length; j++) {
        const m = fenceRe.exec(lines[j]);
        if (m && m[2][0] === ch && m[2].length >= fence.length && m[3].trim() === "") { i = j; break; }
      }
      continue;
    }
    let depth = 0;
    let maxInner = 0;
    let close = -1;
    for (let j = i + 1; j < lines.length; j++) {
      const m = fenceRe.exec(lines[j]);
      if (!m || m[2][0] !== ch) continue;
      if (m[3].trim() !== "") { depth++; maxInner = Math.max(maxInner, m[2].length); }
      else if (depth > 0) { depth--; maxInner = Math.max(maxInner, m[2].length); }
      else if (m[2].length >= fence.length) { close = j; break; }
    }
    if (close < 0) continue;
    if (maxInner >= fence.length) {
      const longer = ch.repeat(maxInner + 1);
      lines[i] = `${indent}${longer}${info}`;
      lines[close] = lines[close].replace(fence[0] === "`" ? /`{3,}/ : /~{3,}/, longer);
    }
    i = close;
  }
  return lines.join("\n");
}

/** 渲染 Markdown 为 HTML 字符串。输出可安全用于 innerHTML。 */
export function renderMarkdown(text: string, opts: RenderOptions = {}): string {
  return md.render(repairNestedMarkdownFences(text), { ...opts });
}

/** 取 MD 大纲 → 渲染成自包含只读 HTML → 新窗口打开（MD 权威，HTML 只读）。 */
export async function exportOutlineHtml(path: string): Promise<void> {
  const res = await fetch(`/api/doc?path=${encodeURIComponent(path)}`);
  if (!res.ok) throw new Error(`读大纲失败：${res.status}`);
  const md = await res.text();
  const html = `<!DOCTYPE html><html lang="zh-CN"><head><meta charset="utf-8">
<title>任务大纲（导出）</title><style>
body{max-width:960px;margin:40px auto;padding:0 24px;font-family:-apple-system,"PingFang SC",sans-serif;
line-height:1.8;color:#1f2328}h1,h2,h3{border-bottom:1px solid #d0d7de;padding-bottom:6px}
pre{background:#f6f8fa;padding:12px;border-radius:6px;overflow:auto}table{border-collapse:collapse}
td,th{border:1px solid #d0d7de;padding:6px 10px}</style></head><body>${renderMarkdown(md)}</body></html>`;
  const url = URL.createObjectURL(new Blob([html], { type: "text/html" }));
  window.open(url, "_blank");
  setTimeout(() => URL.revokeObjectURL(url), 60_000);
}
