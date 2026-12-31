# AemuHello — minimal APK used by `scripts/mcp_demo.py`

A plain Android `Activity` (no Gradle/AndroidX) with a label, an `EditText`, a
`Button` that increments `taps`, and a counter label. `AemuHello.apk` in the
parent directory is prebuilt and signed with a debug key for Android 14
(`minSdk 24`, `targetSdk 34`).

Rebuild on a host with JDK 17 and Android build-tools 34 + platform 34:

```bash
BT="$ANDROID_HOME/build-tools/34.0.0"
JAR="$ANDROID_HOME/platforms/android-34/android.jar"
mkdir -p build/classes
javac -source 8 -target 8 -bootclasspath "$JAR" -d build/classes \
  src/com/example/aemuhello/MainActivity.java
"$BT/d8" --lib "$JAR" --output build/classes build/classes/com/example/aemuhello/*.class
"$BT/aapt2" link -o build/unsigned.apk -I "$JAR" --manifest AndroidManifest.xml \
  --min-sdk-version 24 --target-sdk-version 34 --version-code 1 --version-name 1.0
(cd build/classes && zip -q ../unsigned.apk classes.dex)
"$BT/zipalign" -f 4 build/unsigned.apk build/aligned.apk
keytool -genkeypair -keystore build/debug.jks -storepass android \
  -alias androiddebugkey -keypass android -keyalg RSA -keysize 2048 \
  -validity 10000 -dname 'CN=Android Debug,O=Android,C=US'
"$BT/apksigner" sign --ks build/debug.jks --ks-pass pass:android \
  --key-pass pass:android --out ../AemuHello.apk build/aligned.apk
```
