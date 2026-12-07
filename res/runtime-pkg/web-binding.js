/* 云机绑定状态与绑定/解绑入口（补丁 #134）
 *
 * 和画质面板同一个理由：bundle 是 vite 压缩产物，改 React 要重编整个前端，
 * 而这里只做「显示归属 + 两个 POST」，注入一段脚本就够。
 *
 * 它显示的是云机**自己的**绑定状态（`state/binding.json`），不是页面所在
 * 浏览器的偏好 —— 换一个浏览器打开同一台云机，看到的是同一个答案。
 *
 * 状态机只有两态：未绑定 / 已绑定某台服。绑定成功后云机自动生成访问口令并
 * 同步给游戏服，所以这个面板不显示、也不索取口令。
 */
(function () {
    "use strict";
    if (window.__csBinding) return;
    window.__csBinding = true;

    var API = "/api/v1/control/binding/";
    var POLL_MS = 20000;

    var css = [
        ".csb-rail{position:fixed;left:10px;bottom:88px;z-index:2147483000;",
        "font:12px/1.35 -apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,'PingFang SC','Microsoft YaHei',sans-serif;",
        "color:#e8eaf0;-webkit-user-select:none;user-select:none;pointer-events:auto}",
        ".csb-chip{pointer-events:auto;display:flex;align-items:center;gap:8px;cursor:pointer;",
        "background:rgba(18,20,26,.86);border:1px solid rgba(255,255,255,.14);backdrop-filter:blur(10px);",
        "border-radius:10px;padding:8px 10px;box-shadow:0 6px 20px rgba(0,0,0,.35);transition:background .15s}",
        ".csb-chip:hover{background:rgba(38,42,52,.92)}",
        ".csb-dot{width:8px;height:8px;border-radius:50%;background:#7a8494;display:inline-block;flex:0 0 auto}",
        ".csb-dot[data-on='1']{background:#3ecf8e;box-shadow:0 0 0 3px rgba(62,207,142,.18)}",
        ".csb-label{max-width:180px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}",
        ".csb-panel{display:none;margin-bottom:6px;flex-direction:column;gap:6px;background:rgba(16,18,24,.94);",
        "border:1px solid rgba(255,255,255,.14);backdrop-filter:blur(12px);border-radius:12px;",
        "padding:9px;min-width:248px;box-shadow:0 10px 32px rgba(0,0,0,.45)}",
        ".csb-rail[data-open='1'] .csb-panel{display:flex}",
        ".csb-head{display:flex;align-items:center;justify-content:space-between;color:#9aa3b2;font-size:11px;letter-spacing:.04em;padding:0 2px}",
        ".csb-close{pointer-events:auto;cursor:pointer;padding:0 4px}.csb-close:hover{color:#fff}",
        ".csb-row{display:flex;justify-content:space-between;gap:10px;padding:2px 2px;color:#aeb6c4}",
        ".csb-row b{color:#e8eaf0;font-weight:600;max-width:150px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}",
        ".csb-input{pointer-events:auto;width:100%;box-sizing:border-box;background:rgba(255,255,255,.06);",
        "border:1px solid rgba(255,255,255,.16);border-radius:8px;color:#e8eaf0;padding:7px 8px;font:inherit;outline:none}",
        ".csb-input:focus{border-color:rgba(96,160,255,.65)}",
        ".csb-btn{pointer-events:auto;cursor:pointer;text-align:center;border-radius:8px;padding:7px 8px;",
        "border:1px solid rgba(96,160,255,.5);background:rgba(64,140,255,.2);color:#dce9ff}",
        ".csb-btn:hover{background:rgba(64,140,255,.32)}",
        ".csb-btn[data-kind='danger']{border-color:rgba(255,110,110,.5);background:rgba(255,80,80,.16);color:#ffd8d8}",
        ".csb-btn[data-busy='1']{opacity:.55;pointer-events:none}",
        ".csb-note{color:#8d96a6;font-size:11px;line-height:1.5;padding:2px}",
        ".csb-err{color:#ffb3b3;font-size:11px;line-height:1.5;word-break:break-all}",
        ".csb-toast{position:fixed;left:50%;bottom:56px;transform:translateX(-50%);z-index:2147483001;",
        "background:rgba(20,22,28,.94);border:1px solid rgba(255,255,255,.16);border-radius:10px;",
        "padding:9px 14px;color:#e8eaf0;font:12px/1.5 -apple-system,'PingFang SC','Microsoft YaHei',sans-serif;",
        "box-shadow:0 8px 28px rgba(0,0,0,.5);opacity:0;transition:opacity .18s;pointer-events:none;max-width:70vw}",
        ".csb-toast[data-show='1']{opacity:1}"
    ].join("");

    var state = null;
    var rail, panel, chip, dot, label, body, toastEl, toastTimer, timer;

    function style() {
        var el = document.createElement("style");
        el.textContent = css;
        document.head.appendChild(el);
    }

    function toast(msg, ms) {
        if (!toastEl) {
            toastEl = document.createElement("div");
            toastEl.className = "csb-toast";
            document.body.appendChild(toastEl);
        }
        toastEl.textContent = msg;
        toastEl.setAttribute("data-show", "1");
        clearTimeout(toastTimer);
        toastTimer = setTimeout(function () { toastEl.setAttribute("data-show", "0"); }, ms || 5000);
    }

    function call(action, payload) {
        var opt = { method: "POST", credentials: "same-origin" };
        if (payload) {
            opt.headers = { "Content-Type": "application/json" };
            opt.body = JSON.stringify(payload);
        }
        return fetch(API + action, opt).then(function (r) {
            return r.json().catch(function () { return { ok: false, error: "HTTP " + r.status }; });
        });
    }

    function fmtTime(sec) {
        if (!sec) return "-";
        try {
            var d = new Date(sec * 1000);
            var p = function (n) { return (n < 10 ? "0" : "") + n; };
            return d.getFullYear() + "-" + p(d.getMonth() + 1) + "-" + p(d.getDate()) + " " +
                p(d.getHours()) + ":" + p(d.getMinutes());
        } catch (e) { return String(sec); }
    }

    function nameOf(b) {
        if (!b || b.state !== "bound") return "未绑定";
        return b.server_name || b.server || "已绑定";
    }

    function chipText(b) {
        return b && b.state === "bound" ? "已绑定 · " + nameOf(b) : "未绑定（点击绑定）";
    }

    function paint() {
        var bound = state && state.state === "bound";
        dot.setAttribute("data-on", bound ? "1" : "0");
        label.textContent = chipText(state);
        chip.title = bound ? (state.server || "") : "这台云机还没有归属";
        rail.setAttribute("data-state", bound ? "bound" : "unbound");
        body.innerHTML = "";
        if (bound) {
            body.appendChild(row("服务器", nameOf(state)));
            body.appendChild(row("地址", state.server || "-"));
            body.appendChild(row("绑定时间", fmtTime(state.since)));
            if (state.revision != null) body.appendChild(row("配置版本", "r" + state.revision));
            if (state.restart_required) {
                body.appendChild(note("已下发新配置，重启 stream-server 后生效。"));
            }
            if (state.sync_error) {
                body.appendChild(err("上次同步：" + state.sync_error));
            }
            body.appendChild(button("解除绑定", "danger", function (btn) {
                if (!window.confirm("解除与「" + nameOf(state) + "」的绑定？云机会回到未绑定状态，该服务器将无法再控它。")) return;
                busy(btn, true);
                call("unbind").then(function (res) {
                    busy(btn, false);
                    if (!res || !res.ok) { toast("解绑失败：" + errText(res)); return; }
                    state = res.binding;
                    paint();
                    toast("已解除绑定，云机回到未绑定状态。");
                }).catch(function (e) { busy(btn, false); toast("请求失败：" + e); });
            }));
            body.appendChild(note("解约由云机发起，会通知原服务器删除这条记录。"));
        } else {
            body.appendChild(note("填写游戏服的 WebGame 地址（http://host:port），绑定后云机自动生成访问口令并同步过去。"));
            var input = document.createElement("input");
            input.className = "csb-input";
            input.placeholder = "http://10.0.0.2:25574";
            input.spellcheck = false;
            body.appendChild(input);
            var nameInput = document.createElement("input");
            nameInput.className = "csb-input";
            nameInput.placeholder = "服务器名（可选，如 A）";
            body.appendChild(nameInput);
            var btn = button("绑定", "primary", function (node) {
                var addr = (input.value || "").trim();
                if (!addr) { toast("先填服务器地址"); input.focus(); return; }
                busy(node, true);
                call("bind", { server: addr, name: (nameInput.value || "").trim() || null })
                    .then(function (res) {
                        busy(node, false);
                        if (!res || !res.ok) { toast("绑定失败：" + errText(res)); return; }
                        state = res.binding;
                        paint();
                        toast("已绑定「" + nameOf(state) + "」，口令已开始同步。");
                    })
                    .catch(function (e) { busy(node, false); toast("请求失败：" + e); });
            });
            body.appendChild(btn);
            body.appendChild(note("绑定关系由云机持有，重启不丢；同一时刻只能属于一台服务器。"));
        }
    }

    function errText(res) {
        if (!res) return "未知错误";
        if (res.error) return res.error;
        return "HTTP " + (res.status || "?");
    }

    function row(k, v) {
        var el = document.createElement("div");
        el.className = "csb-row";
        var a = document.createElement("span");
        a.textContent = k;
        var b = document.createElement("b");
        b.textContent = v;
        b.title = v;
        el.appendChild(a);
        el.appendChild(b);
        return el;
    }

    function note(text) {
        var el = document.createElement("div");
        el.className = "csb-note";
        el.textContent = text;
        return el;
    }

    function err(text) {
        var el = document.createElement("div");
        el.className = "csb-err";
        el.textContent = text;
        return el;
    }

    function button(text, kind, onClick) {
        var el = document.createElement("div");
        el.className = "csb-btn";
        if (kind === "danger") el.setAttribute("data-kind", "danger");
        el.textContent = text;
        el.onclick = function (e) {
            e.stopPropagation();
            onClick(el);
        };
        return el;
    }

    function busy(node, on) {
        if (on) node.setAttribute("data-busy", "1");
        else node.removeAttribute("data-busy");
    }

    function refresh() {
        return call("status").then(function (res) {
            if (res && res.ok && res.binding) {
                var changed = JSON.stringify(state) !== JSON.stringify(res.binding);
                state = res.binding;
                if (changed) paint();
            }
        }).catch(function () { /* 服务刚重启/网络抖一下，下一轮再说 */ });
    }

    function build() {
        style();
        rail = document.createElement("div");
        rail.className = "csb-rail";
        rail.setAttribute("data-open", "0");

        panel = document.createElement("div");
        panel.className = "csb-panel";

        var head = document.createElement("div");
        head.className = "csb-head";
        var title = document.createElement("span");
        title.textContent = "云机归属";
        var close = document.createElement("span");
        close.className = "csb-close";
        close.textContent = "—";
        close.title = "收起";
        close.onclick = function (e) { e.stopPropagation(); rail.setAttribute("data-open", "0"); };
        head.appendChild(title);
        head.appendChild(close);
        panel.appendChild(head);

        body = document.createElement("div");
        body.style.display = "flex";
        body.style.flexDirection = "column";
        body.style.gap = "6px";
        panel.appendChild(body);

        chip = document.createElement("div");
        chip.className = "csb-chip";
        dot = document.createElement("span");
        dot.className = "csb-dot";
        label = document.createElement("span");
        label.className = "csb-label";
        label.textContent = "读取中…";
        chip.appendChild(dot);
        chip.appendChild(label);
        chip.onclick = function (e) {
            e.stopPropagation();
            var open = rail.getAttribute("data-open") === "1" ? "0" : "1";
            rail.setAttribute("data-open", open);
            if (open === "1") refresh();
        };

        rail.appendChild(panel);
        rail.appendChild(chip);
        document.body.appendChild(rail);

        // 面板浮在画布上，吃掉所有指针事件，别让点击漏进游戏
        ["pointerdown", "mousedown", "mouseup", "wheel", "touchstart"].forEach(function (ev) {
            rail.addEventListener(ev, function (e) { e.stopPropagation(); }, true);
        });

        refresh();
        timer = setInterval(refresh, POLL_MS);
        window.addEventListener("beforeunload", function () { clearInterval(timer); });
    }

    if (document.readyState === "loading") {
        document.addEventListener("DOMContentLoaded", build);
    } else {
        build();
    }
})();
