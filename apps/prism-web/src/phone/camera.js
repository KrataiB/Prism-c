"use strict";

const $ = (id) => document.getElementById(id);
const state = (text) => { $("state").textContent = text; };

if (document.body.dataset.mode === "send") {
  const token = location.hash.slice(1);
  const canvas = document.createElement("canvas");
  const ctx = canvas.getContext("2d", { alpha: false });
  const start = $("start");
  const stop = $("stop");
  const facing = $("facing");
  const quality = $("quality");
  const video = $("preview");
  const frameCallback = typeof video.requestVideoFrameCallback === "function";
  let source, socket, scheduled;
  let encoding = false;
  const inFlight = [];
  const maxOutstanding = 7;
  let pressure = 0;
  let healthySince = 0;
  let level = 0;
  const profiles = [
    { width: 1920, height: 1080, quality: 0.9 },
    { width: 1920, height: 1080, quality: 0.82 },
    { width: 1280, height: 720, quality: 0.84 },
  ];
  quality.addEventListener("change", () => {
    level = pressure = 0;
    healthySince = performance.now();
  });
  let captured = 0;
  let lastCaptured = 0;
  let accepted = 0;
  let lastReport = 0;
  let lastVideoTime = -1;
  let run = 0;

  function stopSharing(message) {
    ++run;
    encoding = false;
    inFlight.length = 0;
    if (frameCallback && scheduled !== undefined) video.cancelVideoFrameCallback(scheduled);
    else cancelAnimationFrame(scheduled);
    if (socket) socket.close();
    socket = null;
    if (source) source.getTracks().forEach(track => track.stop());
    source = null;
    video.srcObject = null;
    $("empty").hidden = false;
    start.disabled = false;
    facing.disabled = false;
    stop.hidden = true;
    state(message);
  }

  function captureFrame(generation) {
    if (generation !== run) return;
    scheduleFrame(generation);
    if (socket?.readyState !== WebSocket.OPEN || !video.videoWidth) return;
    if (!frameCallback && video.currentTime === lastVideoTime) return;
    lastVideoTime = video.currentTime;
    captured++;
    const now = performance.now();
    // Allow delayed replies, but never build an unbounded TCP or encoder queue.
    if (encoding || inFlight.length >= maxOutstanding || socket.bufferedAmount > 16384 ||
        (inFlight.length && now - inFlight[0] > 240)) {
      pressure = Math.min(12, pressure + 3);
      healthySince = now;
      return;
    }
    if (pressure >= 12) {
      level = Math.min(level + 1, profiles.length - 1);
      pressure = 0;
      healthySince = now;
    } else if (level > 0 && now - healthySince > 8000) {
      level--;
      healthySince = now;
    }
    pressure = Math.max(0, pressure - 1);
    const profile = profiles[quality.value === "auto" ? level : quality.value === "720" ? 2 : 0];
    const portrait = video.videoHeight > video.videoWidth;
    const width = portrait ? profile.height : profile.width;
    const height = portrait ? profile.width : profile.height;
    if (canvas.width !== width || canvas.height !== height) {
      canvas.width = width;
      canvas.height = height;
      ctx.imageSmoothingQuality = "high";
    }
    const scale = Math.min(canvas.width / video.videoWidth, canvas.height / video.videoHeight);
    const w = video.videoWidth * scale;
    const h = video.videoHeight * scale;
    ctx.fillStyle = "black";
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    ctx.drawImage(video, (canvas.width - w) / 2, (canvas.height - h) / 2, w, h);
    encoding = true;
    canvas.toBlob(blob => {
      if (generation !== run) return;
      encoding = false;
      if (!blob) {
        stopSharing("The browser could not prepare a camera frame.");
      } else if (blob.size > 2 * 1024 * 1024) {
        stopSharing("Camera frame too large. Select 720p and try again.");
      } else if (socket?.readyState === WebSocket.OPEN) {
        inFlight.push(performance.now());
        socket.send(blob);
      }
    }, "image/jpeg", profile.quality);
  }

  function scheduleFrame(generation) {
    const callback = () => captureFrame(generation);
    scheduled = frameCallback
      ? video.requestVideoFrameCallback(callback)
      : requestAnimationFrame(callback);
  }

  if (!window.isSecureContext || !navigator.mediaDevices?.getUserMedia) {
    state("Camera sharing needs this HTTPS link with a trusted certificate.");
  } else if (!/^[0-9a-f]{48}$/.test(token)) {
    state("This link is incomplete. Use the full share link from the Mac.");
  } else {
    start.disabled = false;
    state("Ready to request camera access.");
  }

  start.addEventListener("click", async () => {
    const generation = ++run;
    start.disabled = true;
    facing.disabled = true;
    stop.hidden = false;
    accepted = 0;
    lastReport = healthySince = performance.now();
    captured = lastCaptured = pressure = level = 0;
    lastVideoTime = -1;
    $("frameCount").textContent = "";
    state("Waiting for camera permission…");
    try {
      const stream = await navigator.mediaDevices.getUserMedia({
        video: {
          facingMode: { ideal: facing.value },
          width: { ideal: 1920 },
          height: { ideal: 1080 },
          frameRate: { ideal: 30, max: 30 },
        },
        audio: false,
      });
      if (generation !== run) {
        stream.getTracks().forEach(track => track.stop());
        return;
      }
      source = stream;
      video.srcObject = source;
      await video.play();
      if (generation !== run) return;
      $("empty").hidden = true;
      state("Connecting to the Mac…");
      socket = new WebSocket(`wss://${location.host}/camera`);
      socket.onopen = () => {
        if (generation === run) socket.send(token);
      };
      socket.onmessage = ({ data }) => {
        if (generation !== run) return;
        if (data === "ready") {
          state("Sharing camera.");
          scheduleFrame(generation);
        } else if (data === "accepted" || data === "skip") {
          const sent = inFlight.shift();
          if (data === "accepted") accepted += 1;
          const now = performance.now();
          if (sent !== undefined && now - lastReport >= 500) {
            const fps = Math.round((captured - lastCaptured) * 1000 / (now - lastReport));
            lastCaptured = captured;
            lastReport = now;
            $("frameCount").textContent = `Camera ${video.videoWidth}×${video.videoHeight} · ${fps} FPS · Sending ${canvas.width}×${canvas.height} · Mac reply ${Math.round(now - sent)} ms · ${accepted} received`;
          }
        } else {
          const messages = {
            "bad-link": "The Mac rejected this link. Open the latest share link.",
            busy: "Another phone is sharing. Stop that session first.",
            "relay-error": "The Prism relay stopped. Check the monitor on the Mac.",
            "bad-frame": "The Mac could not read a camera frame.",
          };
          stopSharing(messages[data] || "The Mac closed the camera session.");
        }
      };
      socket.onclose = socket.onerror = () => {
        if (generation === run) stopSharing("Connection closed. Check Wi-Fi and try again.");
      };
      source.getVideoTracks()[0].addEventListener("ended", () => {
        if (generation === run) stopSharing("Camera access ended.");
      });
    } catch (error) {
      if (generation === run) stopSharing(`Camera unavailable · ${error.message}`);
    }
  });
  stop.addEventListener("click", () => stopSharing("Camera sharing stopped."));
  window.addEventListener("pagehide", () => stopSharing("Camera sharing stopped."));
  document.addEventListener("visibilitychange", () => {
    if (document.hidden && source) stopSharing("Sharing stopped when you left this page.");
  });
} else {
  const canvas = $("preview");
  const ctx = canvas.getContext("2d", { alpha: false });
  let socket;
  let revision = 0;
  let displayed = 0;
  const pictures = [];
  const gaps = [];
  const period = 1000 / 30;
  let due = 0;
  let lastDraw = 0;
  let animation;
  let fallback;
  let sample = { at: performance.now(), count: 0 };

  function clearPicture() {
    ++revision;
    cancelAnimationFrame(animation);
    clearTimeout(fallback);
    for (const picture of pictures.splice(0)) picture.close?.();
    gaps.length = 0;
    due = lastDraw = 0;
    $("timing").textContent = "—";
    ctx.clearRect(0, 0, canvas.width, canvas.height);
    canvas.hidden = true;
    canvas.parentElement.classList.remove("portrait");
    $("empty").hidden = false;
    $("fps").textContent = "—";
    $("relay").textContent = "—";
    sample = { at: performance.now(), count: displayed };
  }

  async function showPicture(blob, ticket) {
    let image;
    if (typeof createImageBitmap === "function") {
      image = await createImageBitmap(blob);
    } else {
      const url = URL.createObjectURL(blob);
      try {
        image = new Image();
        image.src = url;
        await image.decode();
      } finally {
        URL.revokeObjectURL(url);
      }
    }
    if (ticket !== revision) {
      image.close?.();
      return;
    }
    if (!pictures.length) {
      const now = performance.now();
      if (!due || now - due > period) due = now + 18;
      schedulePresentation();
    }
    if (pictures.length === 2) pictures.shift().close?.();
    pictures.push(image);
  }

  function schedulePresentation() {
    animation = requestAnimationFrame(present);
    // Some desktop browsers suspend animation callbacks for occluded windows.
    fallback = setTimeout(() => present(performance.now()),
      Math.max(4, due - performance.now() + (document.hidden ? 0 : 16)));
  }

  function present(now) {
    cancelAnimationFrame(animation);
    clearTimeout(fallback);
    if (!pictures.length) return;
    // Absorb short arrival bursts and resynchronize after a long stall.
    if (now >= due - 3) {
      if (now - due >= period && pictures.length > 1) pictures.shift().close?.();
      const image = pictures.shift();
      if (canvas.width !== image.width || canvas.height !== image.height) {
        canvas.width = image.width;
        canvas.height = image.height;
        canvas.parentElement.classList.toggle("portrait", image.height > image.width);
      }
      ctx.drawImage(image, 0, 0, canvas.width, canvas.height);
      image.close?.();
      due = now - due >= period ? now + period : due + period;
      if (lastDraw) {
        gaps.push(now - lastDraw);
        if (gaps.length > 90) gaps.shift();
      }
      lastDraw = now;
      displayed++;
    }
    if (pictures.length) schedulePresentation();
    if (!lastDraw) return;
    canvas.hidden = false;
    $("empty").hidden = true;
  }

  function connect() {
    const connection = new WebSocket(`ws://${location.host}/preview`);
    socket = connection;
    connection.onopen = () => connection.send("next");
    connection.onmessage = async ({ data }) => {
      if (data === "clear") {
        clearPicture();
        return;
      }
      try {
        await showPicture(data, revision);
      } catch {
        clearPicture();
      } finally {
        if (connection.readyState === WebSocket.OPEN) connection.send("next");
      }
    };
    connection.onclose = () => {
      clearPicture();
      state("Reconnecting to the local monitor…");
      setTimeout(connect, 750);
    };
  }

  async function update() {
    try {
      const response = await fetch("/status", { cache: "no-store" });
      if (!response.ok) throw new Error("Monitor is unavailable");
      const data = await response.json();
      $("decoded").textContent = data.decoded;
      $("accepted").textContent = data.accepted;
      const size = data.size ? data.size.join("×") : "—";
      $("details").textContent = `Stream ${size} · Prism sent ${data.sent} · Repaired strips ${data.repaired} · Skipped ${data.skipped} · Invalid ${data.invalid}`;
      const now = performance.now();
      if (!canvas.hidden && now - sample.at >= 1000) {
        const sorted = gaps.slice().sort((a, b) => a - b);
        const p95 = sorted[Math.ceil(sorted.length * 0.95) - 1];
        $("timing").textContent = p95 ? `${p95.toFixed(1)} ms` : "—";
        $("fps").textContent = ((displayed - sample.count) * 1000 / (now - sample.at)).toFixed(1);
        sample = { at: now, count: displayed };
      }
      if (data.error) {
        state(data.error);
      } else if (socket?.readyState === WebSocket.OPEN) {
        const message = !data.active ? "Open the share link on the phone to start."
          : canvas.hidden ? "Phone connected. Waiting for Prism decode…"
          : now - lastDraw > 500 ? "Waiting for the next frame…" : "Receiving live video.";
        if ($("state").textContent !== message) state(message);
      }
      $("relay").textContent = data.relay_ms === null ? "—" : `${data.relay_ms} ms`;
    } catch (error) {
      state(`Waiting for the local monitor · ${error.message}`);
    } finally {
      setTimeout(update, 250);
    }
  }
  connect();
  update();
}
