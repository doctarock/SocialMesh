# SocialMesh for Android (test app)

A minimal app for trying Bluetooth meshing between real phones: start it on
two Android phones near each other and they find each other, link up and
sync posts, with no accounts, no internet and no setup.

- `app/.../BleDriver.kt`, `Link.kt`, `GattPipe.kt`: the Bluetooth driver.
  Radio work only (advertise, scan, L2CAP channels and the GATT pipe);
  everything else is the Rust node.
- `app/.../Native.kt`: the node (`apps/mesh-mobile`, built as
  `libsocialmesh.so`); `Mesh.kt` owns the one running node.
- `app/.../MeshService.kt`: keeps the node running in the background, with
  a notification showing the number of links and a Stop button.
- `app/.../Sound.kt`: speaker and microphone for posts by sound.
- `app/.../SitesActivity.kt`, `SiteActivity.kt`, `PublishSiteActivity.kt`:
  the list of sites, the safe viewer, and publishing.
- `app/.../MainActivity.kt`: post, feed, play/listen, and a log of what the
  radio does.

Needs Android 10 (API 29) or newer: that's when Android got L2CAP
connection-oriented channels.

## Build

1. Install [Android Studio](https://developer.android.com/studio). In its
   SDK Manager, also install **NDK (Side by side)**.
2. Rust targets and cargo-ndk:

   ```sh
   rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
   cargo install cargo-ndk
   ```

3. Build the node library into the app (from the repository root; set
   `ANDROID_NDK_HOME` if cargo-ndk can't find the NDK):

   ```sh
   cargo ndk -t arm64-v8a -t armeabi-v7a -t x86_64 -o android/app/src/main/jniLibs build --release -p mesh-mobile
   ```

   Without cargo-ndk, point cargo at the NDK's clang directly (Windows
   shown; `.cmd` drops on other hosts):

   ```sh
   TC=$ANDROID_HOME/ndk/<version>/toolchains/llvm/prebuilt/windows-x86_64/bin
   CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=$TC/aarch64-linux-android29-clang.cmd    CC_aarch64_linux_android=$TC/aarch64-linux-android29-clang.cmd AR_aarch64_linux_android=$TC/llvm-ar.exe      cargo build --release -p mesh-mobile --target aarch64-linux-android
   cp target/aarch64-linux-android/release/libsocialmesh.so android/app/src/main/jniLibs/arm64-v8a/
   ```

4. Open the `android/` folder in Android Studio and run on a phone (twice:
   two phones). Android Studio creates the Gradle wrapper on first sync.
   Or from the command line, with Gradle 8.7+ and JDK 17:
   `gradle assembleDebug testDebugUnitTest`, then
   `adb install -r app/build/outputs/apk/debug/app-debug.apk`.

The emulator has no Bluetooth radio; use real phones.

## What to expect

- Grant the Bluetooth permissions when asked. Android 10/11 calls it
  location permission; the app never reads your location. Nothing is
  required: SocialMesh starts with whatever is available (Bluetooth, Wi-Fi,
  hosts, sound) and picks Bluetooth up when it's turned on. The status card
  says which are on; tap it to turn Bluetooth on.
- Within a few seconds of both apps being open and in range, the log shows
  `Found a node via bluetooth` and `Connected … over ble`.
- Post on one phone; it appears on the other.
- Phones on the same Wi-Fi also link over the LAN; the log names each
  medium.

## Wi-Fi Direct

Phones nearby also link over Wi-Fi Direct, with no router: much faster than
Bluetooth, for photos and sites. Wi-Fi has to be on, but needn't be
connected to anything.

- It's on unless you turn it off (⋮ → **Wi-Fi Direct**). Android 13+ asks
  for "nearby devices"; Android 10–12 call it location (and want Location
  turned on in quick settings to look for phones). The app never reads your
  location.
- One phone forms a group and the others join it by themselves, with no
  prompt: the log shows `Formed a Wi-Fi Direct group` or `Joined a Wi-Fi
  Direct group`, then `Connected … over wifi`.
- Anyone scanning nearby sees this phone's Wi-Fi Direct name (Settings →
  Wi-Fi → Wi-Fi Direct). Make it something that doesn't name you.

## Communities

- **Communities** lists those this phone holds. Follow one and its threads
  show with the posts on the main screen.
- A community's owner can suggest threads to hide. A button under the threads
  shows them anyway.
- Some are copied from forums on the Internet by a bridge, and say so. A
  reply with your name can also go back there: the box under the reply says
  where, and the first time asks whether you agree. **⋮ → Replies outside
  SocialMesh…** changes that later. Anonymous replies always stay here.
- Hold a copied post to open the original in a browser (it asks first), or
  one of yours that went out to take it back.

## Posts, replies and photos

- **Post** with up to four photos. Photos are scaled to 1600 pixels and
  re-encoded before sending, which drops what the camera recorded in the
  file (location, device, time); the library strips JPEG/PNG metadata again.
- Tap a post to open its **thread**; tap any post in it to reply to that
  one.
- **Anonymous**: a new post has no name at all and can't be withdrawn. A
  reply is signed by your key for that thread only: the same "Anonymous"
  name for all your replies in one thread, a different one in every other,
  and nothing links it to you. Both travel to another phone first and are
  published from there, so they can take up to a minute to appear when
  only two phones are around.
- **Long-press** a post to copy it or mute its author. Muting is only on
  this phone: their posts still pass through it to others. ⋮ → **Muted
  people…** unmutes; ⋮ → **Hide posts with no name** hides ownerless posts.
- Photos up to 16 MB arrive by themselves; a post shows "on its way" until
  they do.

## Posts by sound

On one phone tap **Play**; on another, nearby, tap **Listen** (it asks for
the microphone). A short post takes about 30 seconds of warbling tones; the
listener shows `Hearing a post by sound…`, then `New post by sound`. Anyone
in earshot can hear it, so only public posts are played. Turn the media
volume up (a tablet's speaker at low volume isn't heard a step away); a
quiet room helps.

**Sound modem.** With no Bluetooth and no Wi-Fi, the phone switches to
sound by itself (once the microphone is allowed): it listens all the time,
with the screen off too, and every minute or so plays one of its five
newest public posts, taking turns. Before playing it listens, waits a
random moment and listens again, and it holds off while it hears modem
tones from anyone else, even ones too faint to decode. It doesn't hear
itself. **Modem** switches it either way by hand; that holds until
Bluetooth or Wi-Fi changes. The app warns when the media volume is low but
never changes it.

## Hosts

**Hosts** is for nodes reached by address rather than found by radio: a
computer running `mesh run`, or a relay someone shares. Type an address
(`192.168.1.20`, `relay.example.org:7842`) or paste a `mesh1:` invitation.
The phone tries it, remembers the node that answered (a different one at
that address later is refused; an invitation naming another node is
refused at once), and keeps reconnecting over any network, mobile data
included. Nodes announcing themselves on the same Wi-Fi are listed too, and
linked with by themselves; tap one to keep it for when you're elsewhere.
There's no internet-wide search for nodes: that would need a central
directory. Share addresses and invitations instead.

## Passphrase

**⋮ → Passphrase…** (while SocialMesh is running) encrypts your keys on the
phone: your identity, anonymous replies, link and site keys. SocialMesh then
asks for the passphrase each time it starts; if Android restarts it in the
background, a notification says it's locked. Changing or removing it needs
the current passphrase. Forget it and the keys are gone. Posts and sites in
the store aren't encrypted, and keys written before the passphrase was set
may survive in flash until overwritten.

## Sites

**Sites** lists the web pages this phone holds (SPEC.md §10); they arrive
from nearby phones and computers like posts do. Opening one shows it with
scripts off and nothing loaded from the network: every request is answered
by the app from the site's own files, Google Safe Browsing lookups and
WebView metrics are off, and a link to an outside website opens only after
you confirm, in your own browser.

**Publish a site** turns a folder or a `.zip` of web pages into a site: a new
one (with its own key, kept on the phone), a new version of one of yours
(only changed files travel), or an anonymous one that can never be updated.
Photos lose their hidden location and camera details on the way out; files
whose details can't be removed (SVG, PDF) are published only if you agree.
Site keys are stored like the command line's (`sites/<name>.key`).

**Apps** (sites marked "· app", SPEC.md §11) open in the same viewer, with
each site on its own origin. The page runs only SocialMesh's host script; the
app's code runs in a worker with no network. When an app wants to send
something (a vote, a signature), the phone shows exactly what will be sent
and asks: anonymously (signed by a key used only for that app, sent by the
private route), as you, or not at all. Apps can't yet be published from the
phone; use `mesh site publish --app`.

## Known limits

- Android rotates the Bluetooth address itself, on its own schedule (about
  every 15 minutes). The app restarts advertising when the link key
  rotates, but can't force a new address at that moment.
- The node keeps running with the screen off, but Android may still pause
  its timers in deep sleep (Doze), slowing syncs; Bluetooth adverts and
  incoming data wake it.
- A phone sharing its own hotspot doesn't count that as Wi-Fi, so the
  sound modem may switch on there; switch it off with **Modem**.
- Android may refuse the microphone to a background service started while
  the app wasn't open; then the sound modem hears only while the app is
  open.
- The GATT pipe (for Windows and iOS peers) is written but has only been
  checked against the Android API, not run; Android-to-Android uses L2CAP.
  iOS needs its own driver.
