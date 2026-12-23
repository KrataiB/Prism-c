# Preview a phone camera on a Mac

<a name="live-phone-camera-demo"></a>

Use a Mac with the Prism source checkout and [Rust through rustup](https://rustup.rs/). Connect your phone and Mac to the same Wi-Fi. The phone sends video only, and the preview opens on the Mac.

## Start the preview

From the repository root, replace `192.168.1.37` with the Mac's Wi-Fi IPv4 address:

```sh
mkdir -p visual-test-out
phone_dir=$(mktemp -d "$PWD/visual-test-out/phone.XXXXXX")
cargo run --locked --release -p prism-web -- phone \
  --listen 192.168.1.37:8443 --watch-port 8091 --out "$phone_dir/session"
```

Open `http://127.0.0.1:8091/` on the Mac. It waits for the phone's camera.

## Share the camera

1. Transfer `prism-phone-ca.cer` from the printed output directory to the phone over a trusted channel such as AirDrop. Install and trust the temporary certificate so the browser can use the camera over HTTPS. On iPhone, enable the installed certificate under **Settings → General → About → Certificate Trust Settings**. Android settings vary by device. [Apple certificate trust](https://support.apple.com/en-us/102390)
2. On the phone, open the full private URL from `phone-link.txt`, including everything after `#`. Share the link only with the camera operator.
3. Choose a camera, tap **Share camera**, and allow camera access. A live picture should appear in the Mac browser. If video stutters, choose **720p · Lower bandwidth** on the phone. Keep the camera page visible.
4. Tap **Stop sharing** on the phone, press Ctrl-C on the Mac, and remove the temporary certificate from the phone. Each new session generates a new certificate and link.

If the phone cannot open the link, check that both devices are still on the same Wi-Fi, verify the Mac address in the URL, and allow TCP port `8443` on the Mac for the local network. If the page opens with a certificate warning, complete the certificate trust step before trying the camera.
