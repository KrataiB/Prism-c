# Live phone camera demo

Run this on the Mac and replace `192.168.1.37` with the Mac's Wi-Fi IPv4
address. The output directory must be new.

```sh
mkdir -p visual-test-out
phone_dir=$(mktemp -d "$PWD/visual-test-out/phone.XXXXXX")
cargo run --locked --release -p prism-web -- phone \
  --listen 192.168.1.37:8443 --watch-port 8091 --out "$phone_dir/session"
```

1. Open `http://127.0.0.1:8091/` on the Mac. The live monitor shows displayed
   FPS, frame interval p95 over the last 90 intervals, Mac relay time,
   accepted and decoded frames, and skipped frames. At a steady 30 FPS
   the interval is about 33 ms. Longer intervals indicate uneven delivery.
   The phone shows the time from sending a JPEG to receiving its acknowledgment.
2. Transfer `prism-phone-ca.cer` from the printed directory to the phone over
   a trusted channel such as AirDrop. Install that run's temporary CA
   certificate and trust it for HTTPS. On iPhone, enable the installed root
   under **Settings → General → About → Certificate Trust Settings**.
   Android menu names vary. Choose the CA certificate option for browser
   trust. [Apple certificate trust](https://support.apple.com/en-us/102390)
3. On the same Wi-Fi, open the full private URL from `phone-link.txt` in the
   phone browser. Keep the fragment after `#` and share the link only with
   the intended camera operator.
4. Choose the back or front camera, tap **Share camera** and grant permission.
   The **Video** menu works during sharing. **Auto** starts at 1080p,
   adjusts JPEG quality first, then steps down to 720p if necessary.
   Choose **1080p · High detail** to keep the higher quality on a fast
   network, or **720p · Lower bandwidth** for a slower connection.
   The phone reports the actual camera dimensions and the transmitted size.
   The Mac shows the received stream size below the picture.
   Keep the page visible while sharing. Tap **Stop sharing** to release the
   camera and clear the Mac's preview.
5. Stop the Mac server with Ctrl-C when finished and remove the temporary
   Prism certificate from the phone. Each server run has a new link and
   certificate.

The capture page uses trusted HTTPS so it can request camera access. The
browser requests 1920×1080 at up to 30 FPS and sends JPEGs over WSS.
The device can supply fewer pixels or frames. Auto recovers one quality
step after eight seconds without encoder or network pressure. Fixed modes
can skip frames under load. Portrait capture uses a tall canvas and rotates
into the SDK's landscape geometry for transport, then back for display.
The Mac sends each selected picture over Prism UDP loopback in 1920×1080
4:2:2. The local viewer uses the transmitted resolution and
paces decoded pictures at 30 FPS with a two-picture buffer. When a
stage is busy, the next available frame takes priority over queued video.
Mac relay time covers JPEG arrival, Prism transport and preview encoding on
the Mac. It excludes phone capture and the network trip from the phone.
Audio stays off and camera frames are kept in memory. The capture endpoint
accepts one active phone and the monitor listens only on the Mac's loopback
address.
