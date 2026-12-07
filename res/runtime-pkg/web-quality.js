/* 云机画质档位切换（补丁 #133）
 *
 * 为什么是这一段独立脚本，而不是改 React 包：
 * bundle 是 vite 产出的压缩产物，改组件要重编整个前端；而这里要做的事只有
 * 「一个固定悬浮在左侧的工具条 + 一个 POST」，注入一个 <script> 就够了，
 * 上游 selkies-web 升级时也不用重新对齐 JSX。
 *
 * 它调的是 stream-server 的 POST /api/v1/control/quality/<tier>，鉴权走页面
 * 已经装好的 selkies_token cookie，所以这里只需要 credentials: same-origin。
 *
 * 档位不是"渲染参数"，是被控机客户端 options.txt 里四个键；改完必须重启
 * 客户端才生效 —— 界面必须把这个代价说清楚，否则用户会以为点了没反应。
 */
(function () {
    "use strict";
    if (window.__csQuality) return;
    window.__csQuality = true;

    var TIERS = [
        { id: "high", name: "画质优先", hint: "视距 4 · 平滑光照 · mipmap · ~35 fps" },
        { id: "balanced", name: "均衡", hint: "视距 4 · 快速画质 · ~55 fps" },
        { id: "turbo", name: "高帧", hint: "视距 3 · 快速画质 · ~85 fps" }
    ];
    var STORE = "cs.quality.tier";

    var css = [
        ".csq-rail{position:fixed;left:10px;top:50%;transform:translateY(-50%);z-index:2147483000;",
        "display:flex;flex-direction:column;gap:6px;font:12px/1.35 -apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,'PingFang SC','Microsoft YaHei',sans-serif;",
        "color:#e8eaf0;-webkit-user-select:none;user-select:none;pointer-events:auto}",
        ".csq-btn{pointer-events:auto;background:rgba(18,20,26,.86);border:1px solid rgba(255,255,255,.14);",
        "backdrop-filter:blur(10px);border-radius:10px;padding:8px 10px;cursor:pointer;display:flex;",
        "align-items:center;gap:8px;transition:background .15s,border-color .15s;box-shadow:0 6px 20px rgba(0,0,0,.35)}",
        ".csq-btn:hover{background:rgba(38,42,52,.92);border-color:rgba(255,255,255,.28)}",
        ".csq-rail[data-open='1'] .csq-toggle{display:none}",
        ".csq-rail[data-open='0'] .csq-panel{display:none}",
        ".csq-panel{display:flex;flex-direction:column;gap:4px;background:rgba(16,18,24,.92);",
        "border:1px solid rgba(255,255,255,.14);backdrop-filter:blur(12px);border-radius:12px;",
        "padding:8px;min-width:232px;box-shadow:0 10px 32px rgba(0,0,0,.45)}",
        ".csq-head{display:flex;align-items:center;justify-content:space-between;padding:2px 4px 6px;",
        "color:#9aa3b2;font-size:11px;letter-spacing:.04em}",
        ".csq-close{pointer-events:auto;cursor:pointer;color:#9aa3b2;padding:0 4px}",
        ".csq-close:hover{color:#fff}",
        ".csq-item{pointer-events:auto;display:flex;flex-direction:column;gap:2px;padding:7px 9px;",
        "border-radius:9px;border:1px solid transparent;cursor:pointer}",
        ".csq-item:hover{background:rgba(255,255,255,.07)}",
        ".csq-item[data-on='1']{background:rgba(64,140,255,.18);border-color:rgba(96,160,255,.55)}",
        ".csq-item[data-busy='1']{opacity:.55;pointer-events:none}",
        ".csq-name{font-weight:600}",
        ".csq-hint{color:#8d96a6;font-size:11px}",
        ".csq-note{margin-top:2px;padding:6px 8px;border-radius:8px;background:rgba(255,255,255,.05);",
        "color:#9aa3b2;font-size:11px;line-height:1.45}",
        ".csq-toast{position:fixed;left:50%;bottom:56px;transform:translateX(-50%);z-index:2147483001;",
        "background:rgba(20,22,28,.94);border:1px solid rgba(255,255,255,.16);border-radius:10px;",
        "padding:9px 14px;color:#e8eaf0;font:12px/1.5 -apple-system,'PingFang SC','Microsoft YaHei',sans-serif;",
        "box-shadow:0 8px 28px rgba(0,0,0,.5);opacity:0;transition:opacity .18s;pointer-events:none;max-width:70vw}",
        ".csq-toast[data-show='1']{opacity:1}"
    ].join("");

    function style() {
        var el = document.createElement("style");
        el.textContent = css;
        document.head.appendChild(el);
    }

    var toastEl, toastTimer;
    function toast(msg, ms) {
        if (!toastEl) {
            toastEl = document.createElement("div");
            toastEl.className = "csq-toast";
            document.body.appendChild(toastEl);
        }
        toastEl.textContent = msg;
        toastEl.setAttribute("data-show", "1");
        clearTimeout(toastTimer);
        toastTimer = setTimeout(function () {
            toastEl.setAttribute("data-show", "0");
        }, ms || 5200);
    }

    function current() {
        try { return localStorage.getItem(STORE) || ""; } catch (e) { return ""; }
    }
    function remember(id) {
        try { localStorage.setItem(STORE, id); } catch (e) { /* 隐私模式，忽略 */ }
    }

    function apply(id, api, item) {
        item.setAttribute("data-busy", "1");
        fetch(api, { method: "POST", credentials: "same-origin" })
            .then(function (r) {
                return r.json().catch(function () { return { ok: false, error: "HTTP " + r.status }; });
            })
            .then(function (body) {
                item.removeAttribute("data-busy");
                if (!body || !body.ok) {
                    toast("切换失败：" + ((body && (body.error || body.message)) || "未知错误"));
                    return;
                }
                remember(id);
                paint(id);
                if (body.restart === "game") {
                    toast("已切到「" + nameOf(id) + "」，客户端正在重启，约 20–40 秒后画面恢复。");
                } else if (body.restart === "command") {
                    toast("已切到「" + nameOf(id) + "」，正在重启客户端，约 20–40 秒后生效。");
                } else {
                    toast("已写入「" + nameOf(id) + "」，但本机没有托管重启：需手动重启客户端才生效。", 7000);
                }
            })
            .catch(function (err) {
                item.removeAttribute("data-busy");
                toast("请求失败：" + err);
            });
    }

    function nameOf(id) {
        for (var i = 0; i < TIERS.length; i++) if (TIERS[i].id === id) return TIERS[i].name;
        return id;
    }

    function paint(id) {
        var nodes = document.querySelectorAll(".csq-item");
        for (var i = 0; i < nodes.length; i++) {
            nodes[i].setAttribute("data-on", nodes[i].getAttribute("data-tier") === id ? "1" : "0");
        }
    }

    function build() {
        style();
        var rail = document.createElement("div");
        rail.className = "csq-rail";
        rail.setAttribute("data-open", "1");

        var toggle = document.createElement("div");
        toggle.className = "csq-btn csq-toggle";
        toggle.innerHTML = '<span style="width:8px;height:8px;border-radius:2px;background:#4a90ff;display:inline-block"></span>画质';
        toggle.onclick = function (e) {
            e.stopPropagation();
            rail.setAttribute("data-open", "1");
        };

        var panel = document.createElement("div");
        panel.className = "csq-panel";

        var head = document.createElement("div");
        head.className = "csq-head";
        head.innerHTML = "<span>画质档位</span>";
        var close = document.createElement("span");
        close.className = "csq-close";
        close.textContent = "—";
        close.title = "收起";
        close.onclick = function (e) {
            e.stopPropagation();
            rail.setAttribute("data-open", "0");
        };
        head.appendChild(close);
        panel.appendChild(head);

        TIERS.forEach(function (t) {
            var item = document.createElement("div");
            item.className = "csq-item";
            item.setAttribute("data-tier", t.id);
            item.innerHTML = '<span class="csq-name"></span><span class="csq-hint"></span>';
            item.querySelector(".csq-name").textContent = t.name;
            item.querySelector(".csq-hint").textContent = t.hint;
            item.onclick = function (e) {
                e.stopPropagation();
                apply(t.id, "/api/v1/control/quality/" + t.id, item);
            };
            panel.appendChild(item);
        });

        var note = document.createElement("div");
        note.className = "csq-note";
        note.textContent = "切换会重启客户端，20–40 秒；数字为 E2B 8C8G、1280×720、llvmpipe 实测。";
        panel.appendChild(note);

        rail.appendChild(toggle);
        rail.appendChild(panel);
        document.body.appendChild(rail);

        // 挡掉冒泡，避免点工具栏时鼠标事件落到串流画布上（那会真的去点游戏）
        ["pointerdown", "mousedown", "mouseup", "wheel", "touchstart"].forEach(function (ev) {
            rail.addEventListener(ev, function (e) { e.stopPropagation(); }, true);
        });

        paint(current());
    }

    if (document.readyState === "loading") {
        document.addEventListener("DOMContentLoaded", build);
    } else {
        build();
    }
})();
