(() => {
  "use strict";

  const AUDIO_MAGIC = 0x55415241; // "ARAU" little-endian
  const AUDIO_HEADER_SIZE = 12;
  const TARGET_BUFFER_MS = 30;
  const MAX_BUFFER_MS = 80;
  const DEFAULT_PORT = 19720;

  const fallbackImg = document.getElementById("fallback");
  const hud = document.getElementById("hud");
  const urlDebug = new URLSearchParams(window.location.search).has("debug");

  const instanceId =
    typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
      ? crypto.randomUUID()
      : "aria-" + Math.random().toString(16).slice(2) + "-" + Date.now().toString(16);

  const cfg = {
    port: DEFAULT_PORT,
    volume: 1.0,
    engineFps: 0,
    paused: false,
    debug: false,
  };

  let ctrlWs = null;
  let ctrlReconnectTimer = null;
  let ctrlReconnectAttempt = 0;

  let audioWs = null;
  let audioPortTarget = 0;
  let audioReconnectTimer = null;
  let audioCtx = null;
  let gainNode = null;
  let workletNode = null;
  let scriptNode = null;
  let audioInitPromise = null;
  let audioSampleRate = 48000;
  let audioGeneration = 0;
  let bufferedMs = 0;
  let latencyTimer = null;
  let fallbackBuffer = {
    data: new Float32Array(0),
    readPos: 0,
    writePos: 0,
    count: 0,
    capacity: 0,
    sampleRate: 48000,
    generation: 0,
  };

  const state = {
    conn: "disconnected",
    audioConn: "idle",
    rendering: false,
    playing: false,
    audioPort: 0,
    audioDelayMs: 0,
  };

  function isDebugVisible() {
    return urlDebug || cfg.debug;
  }

  function updateVisibility() {
    const showFallback = !state.rendering && !!fallbackImg.getAttribute("src");
    fallbackImg.classList.toggle("visible", showFallback);
  }

  function updateHud() {
    const visible = isDebugVisible();
    hud.classList.toggle("visible", visible);
    if (!visible) return;
    hud.textContent =
      `ctrl: ${state.conn} (:${cfg.port})\n` +
      `audio: ${state.audioConn} (:${state.audioPort})\n` +
      `rendering: ${state.rendering}  playing: ${state.playing}\n` +
      `paused: ${cfg.paused}  vol: ${Math.round(cfg.volume * 100)}%\n` +
      `sr: ${audioSampleRate}Hz  buf: ${bufferedMs.toFixed(1)}ms  delay: ${state.audioDelayMs.toFixed(1)}ms\n` +
      `fps: ${cfg.engineFps}`;
  }

  function parsePort(raw) {
    const n = parseInt(String(raw || "").trim(), 10);
    if (Number.isFinite(n) && n >= 1024 && n <= 65535) {
      return n;
    }
    return DEFAULT_PORT;
  }

  // ---------------- WebAudio PCM 播放器（AudioWorklet + Blob URL） ----------------

  const WORKLET_CODE = `
class AriaPcmProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.capFrames = Math.max(4096, Math.round(sampleRate * 0.25));
    this.bufL = new Float32Array(this.capFrames);
    this.bufR = new Float32Array(this.capFrames);
    this.readIdx = 0;
    this.writeIdx = 0;
    this.count = 0;
    this.generation = 0;
    this.targetFrames = Math.round(sampleRate * ${TARGET_BUFFER_MS} / 1000);
    this.maxFrames = Math.round(sampleRate * ${MAX_BUFFER_MS} / 1000);
    this.lastSampleL = 0;
    this.lastSampleR = 0;
    this.reportCounter = 0;

    this.port.onmessage = (ev) => {
      const msg = ev.data;
      if (!msg) return;
      if (msg.type === "reset") {
        this.readIdx = 0;
        this.writeIdx = 0;
        this.count = 0;
        this.lastSampleL = 0;
        this.lastSampleR = 0;
        return;
      }
      if (msg.type === "pcm") {
        const gen = msg.generation >>> 0;
        if (gen !== this.generation) {
          this.generation = gen;
          this.readIdx = 0;
          this.writeIdx = 0;
          this.count = 0;
          this.lastSampleL = 0;
          this.lastSampleR = 0;
        }
        const samples = msg.samples;
        const frames = samples.length >> 1;
        for (let i = 0; i < frames; i += 1) {
          if (this.count >= this.capFrames) {
            this.readIdx = (this.readIdx + 1) % this.capFrames;
            this.count -= 1;
          }
          this.bufL[this.writeIdx] = samples[i * 2];
          this.bufR[this.writeIdx] = samples[i * 2 + 1];
          this.writeIdx = (this.writeIdx + 1) % this.capFrames;
          this.count += 1;
        }
        // 超过上限水位时丢弃旧帧拉回目标水位，防止延迟累积漂移
        if (this.count > this.maxFrames) {
          const drop = this.count - this.targetFrames;
          this.readIdx = (this.readIdx + drop) % this.capFrames;
          this.count -= drop;
        }
      }
    };
  }

  process(_inputs, outputs) {
    const out = outputs[0];
    if (!out || out.length === 0) return true;
    const outL = out[0];
    const outR = out.length > 1 ? out[1] : null;
    const n = outL.length;

    for (let i = 0; i < n; i += 1) {
      if (this.count > 0) {
        const l = this.bufL[this.readIdx];
        const r = this.bufR[this.readIdx];
        this.readIdx = (this.readIdx + 1) % this.capFrames;
        this.count -= 1;
        this.lastSampleL = l;
        this.lastSampleR = r;
        outL[i] = l;
        if (outR) outR[i] = r;
      } else {
        // 欠载时指数衰减归零，避免爆音咔哒
        this.lastSampleL *= 0.85;
        this.lastSampleR *= 0.85;
        if (Math.abs(this.lastSampleL) < 1e-5) this.lastSampleL = 0;
        if (Math.abs(this.lastSampleR) < 1e-5) this.lastSampleR = 0;
        outL[i] = this.lastSampleL;
        if (outR) outR[i] = this.lastSampleR;
      }
    }

    this.reportCounter += n;
    if (this.reportCounter >= Math.round(sampleRate * 0.2)) {
      this.reportCounter = 0;
      this.port.postMessage({
        type: "buffer",
        ms: (this.count * 1000) / sampleRate,
      });
    }
    return true;
  }
}

registerProcessor("aria-pcm-processor", AriaPcmProcessor);
`;

  function applyGain() {
    if (!gainNode || !audioCtx) return;
    const target = Math.max(0, Math.min(1, cfg.volume));
    try {
      gainNode.gain.setTargetAtTime(target, audioCtx.currentTime, 0.015);
    } catch (_) {
      gainNode.gain.value = target;
    }
  }

  function resetFallbackRing(sr) {
    const capFrames = Math.max(4096, Math.round(sr * 0.25));
    fallbackBuffer = {
      data: new Float32Array(capFrames * 2),
      readPos: 0,
      writePos: 0,
      count: 0,
      capacity: capFrames,
      sampleRate: sr,
      generation: 0,
    };
  }

  function pushFallbackPcm(gen, sr, samples) {
    if (fallbackBuffer.sampleRate !== sr || fallbackBuffer.capacity === 0) {
      resetFallbackRing(sr);
    }
    if (gen !== fallbackBuffer.generation) {
      fallbackBuffer.generation = gen;
      fallbackBuffer.readPos = 0;
      fallbackBuffer.writePos = 0;
      fallbackBuffer.count = 0;
    }
    const frames = samples.length >> 1;
    const cap = fallbackBuffer.capacity;
    for (let i = 0; i < frames; i += 1) {
      if (fallbackBuffer.count >= cap) {
        fallbackBuffer.readPos = (fallbackBuffer.readPos + 1) % cap;
        fallbackBuffer.count -= 1;
      }
      const w = fallbackBuffer.writePos * 2;
      fallbackBuffer.data[w] = samples[i * 2];
      fallbackBuffer.data[w + 1] = samples[i * 2 + 1];
      fallbackBuffer.writePos = (fallbackBuffer.writePos + 1) % cap;
      fallbackBuffer.count += 1;
    }
    const maxFrames = Math.round((sr * MAX_BUFFER_MS) / 1000);
    const targetFrames = Math.round((sr * TARGET_BUFFER_MS) / 1000);
    if (fallbackBuffer.count > maxFrames) {
      const drop = fallbackBuffer.count - targetFrames;
      fallbackBuffer.readPos = (fallbackBuffer.readPos + drop) % cap;
      fallbackBuffer.count -= drop;
    }
    bufferedMs = (fallbackBuffer.count * 1000) / sr;
  }

  async function ensureAudioGraph() {
    if (audioCtx && (workletNode || scriptNode)) {
      if (audioCtx.state === "suspended" && !cfg.paused) {
        audioCtx.resume().catch(() => {});
      }
      return true;
    }
    if (audioInitPromise) return audioInitPromise;

    audioInitPromise = (async () => {
      const Ctor = window.AudioContext || window.webkitAudioContext;
      if (!Ctor) {
        state.audioConn = "no-webaudio";
        updateHud();
        return false;
      }
      const ctx = new Ctor({ latencyHint: "interactive" });
      audioCtx = ctx;
      audioSampleRate = ctx.sampleRate || 48000;

      const gain = ctx.createGain();
      gain.gain.value = Math.max(0, Math.min(1, cfg.volume));
      gain.connect(ctx.destination);
      gainNode = gain;

      if (ctx.audioWorklet && typeof Blob !== "undefined" && typeof URL !== "undefined") {
        let blobUrl = null;
        try {
          const blob = new Blob([WORKLET_CODE], { type: "application/javascript" });
          blobUrl = URL.createObjectURL(blob);
          await ctx.audioWorklet.addModule(blobUrl);
          const node = new AudioWorkletNode(ctx, "aria-pcm-processor", {
            numberOfInputs: 0,
            numberOfOutputs: 1,
            outputChannelCount: [2],
          });
          node.port.onmessage = (ev) => {
            if (ev.data && ev.data.type === "buffer") {
              bufferedMs = ev.data.ms;
            }
          };
          node.connect(gain);
          workletNode = node;
          if (blobUrl) URL.revokeObjectURL(blobUrl);
          if (ctx.state === "suspended" && !cfg.paused) {
            ctx.resume().catch(() => {});
          }
          sendHello();
          return true;
        } catch (_) {
          if (blobUrl) URL.revokeObjectURL(blobUrl);
        }
      }

      // 回退路径：ScriptProcessorNode（兼容极旧 CEF）
      resetFallbackRing(audioSampleRate);
      const sp = ctx.createScriptProcessor(512, 0, 2);
      sp.onaudioprocess = (ev) => {
        const outL = ev.outputBuffer.getChannelData(0);
        const outR = ev.outputBuffer.getChannelData(1);
        const cap = fallbackBuffer.capacity;
        for (let i = 0; i < outL.length; i += 1) {
          if (fallbackBuffer.count > 0 && cap > 0) {
            const r = fallbackBuffer.readPos * 2;
            outL[i] = fallbackBuffer.data[r];
            outR[i] = fallbackBuffer.data[r + 1];
            fallbackBuffer.readPos = (fallbackBuffer.readPos + 1) % cap;
            fallbackBuffer.count -= 1;
          } else {
            outL[i] = 0;
            outR[i] = 0;
          }
        }
        bufferedMs =
          fallbackBuffer.sampleRate > 0
            ? (fallbackBuffer.count * 1000) / fallbackBuffer.sampleRate
            : 0;
      };
      sp.connect(gain);
      scriptNode = sp;
      if (ctx.state === "suspended" && !cfg.paused) {
        ctx.resume().catch(() => {});
      }
      sendHello();
      return true;
    })();

    try {
      return await audioInitPromise;
    } finally {
      audioInitPromise = null;
    }
  }

  function resetAudioBuffer() {
    if (workletNode) {
      workletNode.port.postMessage({ type: "reset" });
    }
    fallbackBuffer.readPos = 0;
    fallbackBuffer.writePos = 0;
    fallbackBuffer.count = 0;
    bufferedMs = 0;
  }

  function handleAudioPacket(buf) {
    if (!(buf instanceof ArrayBuffer) || buf.byteLength <= AUDIO_HEADER_SIZE) return;
    const view = new DataView(buf, 0, AUDIO_HEADER_SIZE);
    if (view.getUint32(0, true) !== AUDIO_MAGIC) return;
    const gen = view.getUint32(4, true);
    const sr = view.getUint32(8, true);
    const sampleBytes = buf.byteLength - AUDIO_HEADER_SIZE;
    if (sampleBytes < 8 || (sampleBytes & 7) !== 0) return;
    const samples = new Float32Array(buf, AUDIO_HEADER_SIZE, sampleBytes >> 2);
    audioGeneration = gen;
    if (workletNode) {
      const copy = new Float32Array(samples);
      workletNode.port.postMessage(
        { type: "pcm", generation: gen, sampleRate: sr, samples: copy },
        [copy.buffer]
      );
    } else if (scriptNode) {
      pushFallbackPcm(gen, sr, samples);
    }
  }

  function startLatencyReporter() {
    if (latencyTimer) return;
    latencyTimer = setInterval(() => {
      if (!ctrlWs || ctrlWs.readyState !== WebSocket.OPEN) return;
      if (!audioCtx || state.audioConn !== "connected") return;
      const base = (audioCtx.baseLatency || 0) * 1000;
      const out = (audioCtx.outputLatency || 0) * 1000;
      const delayMs = Math.max(0, Math.min(250, base + out + bufferedMs));
      state.audioDelayMs = delayMs;
      sendCtrlJson({ type: "latency", audioDelayMs: delayMs });
      updateHud();
    }, 1000);
  }

  function stopLatencyReporter() {
    if (latencyTimer) {
      clearInterval(latencyTimer);
      latencyTimer = null;
    }
  }

  function disconnectAudio() {
    if (audioReconnectTimer) {
      clearTimeout(audioReconnectTimer);
      audioReconnectTimer = null;
    }
    if (audioWs) {
      const old = audioWs;
      audioWs = null;
      old.onopen = null;
      old.onmessage = null;
      old.onclose = null;
      old.onerror = null;
      try {
        old.close();
      } catch (_) {}
    }
    resetAudioBuffer();
    state.audioConn = "idle";
    stopLatencyReporter();
    updateHud();
  }

  function syncAudioConnection(port) {
    const nextPort = port > 0 && port <= 65535 && !cfg.paused ? port : 0;
    state.audioPort = port;
    if (nextPort === 0) {
      audioPortTarget = 0;
      disconnectAudio();
      return;
    }
    if (audioPortTarget === nextPort && audioWs && (audioWs.readyState === WebSocket.OPEN || audioWs.readyState === WebSocket.CONNECTING)) {
      return;
    }
    audioPortTarget = nextPort;
    connectAudio(nextPort);
  }

  async function connectAudio(port) {
    disconnectAudio();
    if (audioPortTarget !== port || cfg.paused) return;
    const ready = await ensureAudioGraph();
    if (!ready || audioPortTarget !== port || cfg.paused) return;

    state.audioConn = "connecting";
    updateHud();
    let sock;
    try {
      sock = new WebSocket(`ws://127.0.0.1:${port}`);
    } catch (_) {
      state.audioConn = "error";
      updateHud();
      scheduleAudioReconnect(port);
      return;
    }
    sock.binaryType = "arraybuffer";
    audioWs = sock;

    sock.onopen = () => {
      if (audioWs !== sock) return;
      state.audioConn = "connected";
      resetAudioBuffer();
      startLatencyReporter();
      updateHud();
    };

    sock.onmessage = (ev) => {
      if (audioWs !== sock) return;
      if (ev.data instanceof ArrayBuffer) {
        handleAudioPacket(ev.data);
      }
    };

    sock.onclose = () => {
      if (audioWs !== sock) return;
      audioWs = null;
      state.audioConn = "idle";
      stopLatencyReporter();
      resetAudioBuffer();
      updateHud();
      if (audioPortTarget === port && !cfg.paused) {
        scheduleAudioReconnect(port);
      }
    };

    sock.onerror = () => {
      if (audioWs !== sock) return;
      state.audioConn = "error";
      updateHud();
    };
  }

  function scheduleAudioReconnect(port) {
    if (audioReconnectTimer || audioPortTarget !== port || cfg.paused) return;
    audioReconnectTimer = setTimeout(() => {
      audioReconnectTimer = null;
      if (audioPortTarget === port && !cfg.paused) {
        connectAudio(port);
      }
    }, 1000);
  }

  // ---------------- 控制信标 WebSocket ----------------

  function sendCtrlJson(obj) {
    if (ctrlWs && ctrlWs.readyState === WebSocket.OPEN) {
      ctrlWs.send(JSON.stringify(obj));
    }
  }

  function sendHello() {
    sendCtrlJson({
      type: "hello",
      version: 2,
      instanceId,
      sampleRate: audioSampleRate,
      engineFps: cfg.engineFps,
      paused: cfg.paused,
    });
  }

  function scheduleCtrlReconnect() {
    if (ctrlReconnectTimer) return;
    const delays = [1000, 2000, 5000];
    const wait = delays[Math.min(ctrlReconnectAttempt, delays.length - 1)];
    ctrlReconnectAttempt += 1;
    ctrlReconnectTimer = setTimeout(() => {
      ctrlReconnectTimer = null;
      connectCtrl();
    }, wait);
  }

  function disconnectCtrl(sendGoodbye) {
    if (ctrlReconnectTimer) {
      clearTimeout(ctrlReconnectTimer);
      ctrlReconnectTimer = null;
    }
    if (ctrlWs) {
      const old = ctrlWs;
      ctrlWs = null;
      if (sendGoodbye && old.readyState === WebSocket.OPEN) {
        try {
          old.send(JSON.stringify({ type: "goodbye", instanceId }));
        } catch (_) {}
      }
      old.onopen = null;
      old.onmessage = null;
      old.onclose = null;
      old.onerror = null;
      try {
        old.close();
      } catch (_) {}
    }
    state.conn = "disconnected";
    state.rendering = false;
    state.playing = false;
    syncAudioConnection(0);
    updateVisibility();
    updateHud();
  }

  function connectCtrl() {
    disconnectCtrl(false);
    state.conn = "connecting";
    updateHud();
    let sock;
    try {
      sock = new WebSocket(`ws://127.0.0.1:${cfg.port}`);
    } catch (_) {
      state.conn = "error";
      updateHud();
      scheduleCtrlReconnect();
      return;
    }
    ctrlWs = sock;

    sock.onopen = () => {
      if (ctrlWs !== sock) return;
      ctrlReconnectAttempt = 0;
      state.conn = "connected";
      sendHello();
      updateHud();
    };

    sock.onmessage = (ev) => {
      if (ctrlWs !== sock || typeof ev.data !== "string") return;
      let msg;
      try {
        msg = JSON.parse(ev.data);
      } catch (_) {
        return;
      }
      if (msg.type === "state") {
        state.rendering = !!msg.rendering;
        state.playing = !!msg.playing;
        const port = typeof msg.audioPort === "number" ? msg.audioPort : 0;
        syncAudioConnection(port);
        updateVisibility();
        updateHud();
      }
    };

    sock.onclose = () => {
      if (ctrlWs !== sock) return;
      ctrlWs = null;
      state.conn = "disconnected";
      state.rendering = false;
      state.playing = false;
      syncAudioConnection(0);
      updateVisibility();
      updateHud();
      scheduleCtrlReconnect();
    };

    sock.onerror = () => {
      if (ctrlWs !== sock) return;
      state.conn = "error";
      updateHud();
    };
  }

  function sendGoodbyeOnce() {
    disconnectCtrl(true);
  }

  // ---------------- Wallpaper Engine 属性回调 ----------------

  window.wallpaperPropertyListener = {
    applyUserProperties(props) {
      let needReconnect = false;

      if (props.port && props.port.value !== undefined) {
        const nextPort = parsePort(props.port.value);
        if (nextPort !== cfg.port) {
          cfg.port = nextPort;
          needReconnect = true;
        }
      }
      if (props.volume && typeof props.volume.value === "number") {
        cfg.volume = Math.max(0, Math.min(1, props.volume.value / 100));
        applyGain();
      }
      if (props.fallback_image) {
        const raw = props.fallback_image.value || "";
        if (raw) {
          fallbackImg.src = raw.startsWith("file:") ? raw : "file:///" + raw.replace(/\\/g, "/");
        } else {
          fallbackImg.removeAttribute("src");
        }
        updateVisibility();
      }
      if (props.debug && typeof props.debug.value === "boolean") {
        cfg.debug = props.debug.value;
      }

      if (needReconnect) {
        connectCtrl();
      }
      updateHud();
    },

    applyGeneralProperties(props) {
      if (props.fps && typeof props.fps === "number") {
        cfg.engineFps = Math.max(0, Math.round(props.fps));
        sendHello();
      }
      updateHud();
    },

    setPaused(isPaused) {
      cfg.paused = !!isPaused;
      sendCtrlJson({ type: "visibility", paused: cfg.paused });
      if (cfg.paused) {
        disconnectAudio();
        if (audioCtx && audioCtx.state === "running") {
          audioCtx.suspend().catch(() => {});
        }
      } else {
        if (audioCtx && audioCtx.state === "suspended") {
          audioCtx.resume().catch(() => {});
        }
        if (state.audioPort > 0) {
          syncAudioConnection(state.audioPort);
        }
      }
      updateHud();
    },
  };

  window.addEventListener("pagehide", sendGoodbyeOnce);
  window.addEventListener("beforeunload", sendGoodbyeOnce);

  updateVisibility();
  updateHud();
  connectCtrl();
})();
