/*
 * web-keepalive.js — selkies-web 前端补丁 #130
 *
 * 为什么需要它
 * ------------
 * 官方 bundle 里有三处会发 `STOP_VIDEO`：切到后台标签页（hidden 250ms 后）、
 * `pipelineControl` 的视频开关、数据通道关闭时视频本来处于关闭状态。服务端收到
 * 之后会把"视频闸门"关掉，采集循环照跑但一帧都不出——页面上的表现就是
 * **画面定格、HUD 掉到 0 fps，但 WebSocket 活着、鼠标键盘和声音都正常**。
 *
 * 官方自己的补救是在"回到前台"和"连接/恢复后"各发最多 3 次 `START_VIDEO`，
 * 第 4 次就放弃（websockets 模式干脆把 socket 关掉重连）。一旦这 3 次都落空，
 * 或者页面根本没经历过 hidden -> visible 的切换，就再也没人把它叫醒了。
 *
 * 这个补丁不碰 minified 代码，只做一件事：只要标签页是可见的、socket 是开的，
 * 而解码出来的画面连续 3 秒没有前进，就每 3 秒补发一次 `START_VIDEO`，无限次。
 * 服务端的 `start()` 是幂等的，多发不会有害；画面正常时它一次都不发。
 */
(function () {
  "use strict";

  // 连续多少秒没有新 chunk 才算"停了"。
  var STALL_SECONDS = 3;
  // 判定停住之后，每隔多少秒补发一次 START_VIDEO。
  var SEND_EVERY = 3;

  var seenChunks = -1;
  var stall = 0;
  var sent = 0;

  function alive() {
    // `window.fps` 由 bundle 的 stats 通道维护；`videoChunksReceived` 是累计
    // 解码 chunk 数。两者任一在动就算"画面活着"。
    if (window.fps > 0) {
      seenChunks = window.videoChunksReceived || 0;
      return true;
    }
    var n = window.videoChunksReceived || 0;
    if (n !== seenChunks) {
      seenChunks = n;
      return true;
    }
    return false;
  }

  function tick() {
    // `window.selkiesTransport` 是 bundle 暴露出来的 WebSocket（websockets 模式）；
    // 没连上、后台标签页、以及没有这个对象时都不打扰服务端。
    var socket = window.selkiesTransport;
    if (document.hidden || !socket || socket.readyState !== 1) {
      stall = 0;
      sent = 0;
      seenChunks = -1;
      return;
    }
    if (alive()) {
      stall = 0;
      sent = 0;
      return;
    }
    stall += 1;
    if (stall < STALL_SECONDS || stall % SEND_EVERY !== 0) {
      return;
    }
    try {
      socket.send("START_VIDEO");
    } catch (e) {
      return;
    }
    sent += 1;
    console.warn(
      "[keepalive] " +
        stall +
        "s without decoded video while the tab is visible - sent START_VIDEO (#" +
        sent +
        ")"
    );
  }

  if (typeof window !== "undefined") {
    window.__selkiesKeepalive = {
      version: 1,
      sent: function () {
        return sent;
      },
    };
    setInterval(tick, 1000);
  }
})();
