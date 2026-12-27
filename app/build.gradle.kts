import java.io.FileInputStream
import java.security.MessageDigest
import java.util.zip.GZIPInputStream

plugins {
    id("com.android.application")
}

// ABIs to build native code for. Releases ship arm64 only; pass e.g.
// -PtargetAbis=x86_64 (comma-separated) to run on an x86_64 emulator.
val targetAbis = (project.findProperty("targetAbis") as String? ?: "arm64-v8a")
    .split(",").map { it.trim() }.filter { it.isNotEmpty() }

android {
    namespace = "dev.notune.transcribe"
    compileSdk = 36

    defaultConfig {
        applicationId = "dev.notune.transcribe.mod"
        minSdk = 26
        targetSdk = 36
        versionCode = 34
        versionName = "0.2.4-mod.10"
        // Set by `ship apk`, so the app info shows exactly which build is installed.
        versionNameSuffix = (project.findProperty("shipStamp") as String?)?.let { " ($it)" }
        ndk {
            abiFilters += targetAbis
        }
    }

    // "standard" (GitHub releases, Google Play) ships the Canary model;
    // "fdroid" is the same app without it: F-Droid builds everything from
    // source, so users import a model they downloaded in their browser.
    // Stored uncompressed so a bundled ONNX model can be streamed out quickly.
    androidResources {
        noCompress += "onnx"
    }

    flavorDimensions += "distribution"
    productFlavors {
        create("standard") {
            dimension = "distribution"
            buildConfigField("boolean", "SUPPORTS_BGMASR_ONNX", "true")
        }
        create("fdroid") {
            dimension = "distribution"
            buildConfigField("boolean", "SUPPORTS_BGMASR_ONNX", "false")
        }
    }

    buildFeatures {
        buildConfig = true
    }

    signingConfigs {
        create("release") {
            val ksFile = rootProject.file("release.keystore")
            if (ksFile.exists()) {
                storeFile = ksFile
                storePassword = System.getenv("STORE_PASS") ?: "password"
                keyAlias = System.getenv("KEY_ALIAS") ?: "release"
                keyPassword = System.getenv("KEY_PASS") ?: "password"
            }
        }
    }

    buildTypes {
        release {
            // R8 drops the unused parts of Material/AppCompat. Native code
            // calls back into Java by name; proguard-rules.pro keeps those.
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            signingConfig = signingConfigs.getByName("release")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_1_8
        targetCompatibility = JavaVersion.VERSION_1_8
    }

    testOptions {
        unitTests.isReturnDefaultValues = true
    }

    // Source sets — the Rust-built .so files land in jniLibs via cargo-ndk
    sourceSets {
        getByName("main") {
            jniLibs.srcDirs("src/main/jniLibs")
        }
    }

    packaging {
        jniLibs {
            useLegacyPackaging = false          // extractNativeLibs=false (16KB safe)
            // Already stripped of debug info by cargoNdkBuild; AGP's stripping
            // would also remove the function names native crash traces show.
            keepDebugSymbols += "**/*.so"
            excludes += "**/libonnxruntime4j_jni.so"
        }
    }

    // Play Asset Delivery: large model files go into a separate asset pack
    // so the base module stays under the 200 MB Play Store limit. Only the
    // standard flavor is built as a bundle.
    assetPacks += listOf(":model_assets")
}

// For APK builds (assemble/install), asset packs are ignored by AGP so we
// must include the asset-pack assets as an extra source directory.  For
// bundle builds the asset pack module handles delivery and we must NOT add
// the directory here (would cause duplicate-resource errors).
val isBundle = gradle.startParameter.taskNames.any {
    it.contains("bundle", ignoreCase = true)
}
if (!isBundle) {
    android.sourceSets.getByName("standard") {
        assets.srcDirs(rootProject.file("model_assets/src/main/assets"))
    }
}

// Optional: -PbundleOnnx=/path/to/bgmasr-bg-int8.onnx bakes an ONNX model into
// the standard APK under assets/bundled-models/. ModelsActivity copies it into
// the models folder on first open, so it shows up like an imported model.
// The model file stays out of git; builds without the property are unchanged.
val bundleOnnx = (project.findProperty("bundleOnnx") as String?)?.let { file(it) }
if (bundleOnnx != null) {
    require(bundleOnnx.isFile && bundleOnnx.name.endsWith(".onnx")) {
        "bundleOnnx must point to an existing .onnx file: $bundleOnnx"
    }
    val bundledDir = layout.buildDirectory.dir("generated/bundledModels").get().asFile
    val stageBundledModel by tasks.registering(Copy::class) {
        from(bundleOnnx)
        into(File(bundledDir, "bundled-models"))
    }
    android.sourceSets.getByName("standard") {
        assets.srcDirs(bundledDir)
    }
    tasks.matching { it.name.matches(Regex("(merge|generate)Standard\\w*Assets")) }
        .configureEach { dependsOn(stageBundledModel) }
}

dependencies {
    // Material Components (Material 3 / Material You). Pulls in AppCompat.
    implementation("com.google.android.material:material:1.12.0")
    // Rust loads libonnxruntime.so directly; F-Droid ships no prebuilt runtime.
    "standardImplementation"("com.microsoft.onnxruntime:onnxruntime-android:1.32.0")

    // Local JVM unit tests (ModelStore, PendingSwitchState).
    testImplementation("junit:junit:4.13.2")

    // Material/AppCompat transitively pull the legacy kotlin-stdlib-jdk7/jdk8:1.6.21
    // (via kotlinx-coroutines-android), whose classes were folded into
    // kotlin-stdlib in Kotlin 1.8 — causing duplicate-class build failures.
    // Align them with the resolved kotlin-stdlib (1.8.22), where they are empty
    // stubs. See https://kotlinlang.org/docs/whatsnew18.html#kotlin-stdlib
    constraints {
        implementation("org.jetbrains.kotlin:kotlin-stdlib-jdk7:1.8.22")
        implementation("org.jetbrains.kotlin:kotlin-stdlib-jdk8:1.8.22")
    }
}

// ---------------------------------------------------------------------------
// Rust / cargo-ndk build task
// ---------------------------------------------------------------------------

val cargoNdkBuild by tasks.registering(Exec::class) {
    description = "Build Rust native code via cargo-ndk"
    group = "build"

    workingDir = rootProject.projectDir   // Cargo.toml lives at project root

    // Detect NDK path from local.properties or env
    val ndkDir = project.findProperty("ndk.dir")?.toString()
        ?: System.getenv("ANDROID_NDK_HOME")
        ?: System.getenv("ANDROID_NDK")
        ?: android.ndkDirectory.absolutePath

    environment("ANDROID_NDK_HOME", ndkDir)
    // transcribe-cpp-sys builds its C++ core through CMake, whose Android
    // platform detection needs one of these (ANDROID_NDK_HOME is not enough).
    environment("ANDROID_NDK_ROOT", ndkDir)
    environment("ANDROID_NDK", ndkDir)
    // ggml cannot autodetect the CPU when cross-compiling and falls back to
    // baseline armv8-a, losing the dotprod/fp16 kernels its quantized matmuls
    // rely on (several times slower). armv8.2-a+dotprod+fp16 is supported by
    // arm64 phones from ~2018 on; the engine refuses older CPUs with a clear
    // error at load (see check_cpu_features in src/engine.rs) instead of
    // crashing mid-inference.
    environment("TRANSCRIBE_CMAKE_ARGS", "-DGGML_CPU_ARM_ARCH=armv8.2-a+dotprod+fp16")

    val jniLibsDir = project.file("src/main/jniLibs")

    commandLine(
        listOf("cargo", "ndk") +
            targetAbis.flatMap { listOf("-t", it) } +
            listOf("-o", jniLibsDir.absolutePath, "build", "--release")
    )

    // Copy libc++_shared.so from NDK (needed because Rust links against it
    // dynamically), then drop the debug info from both libraries: the NDK's
    // libc++ alone carries 7.5 MB of it. The symbol tables stay, so native crash
    // traces keep their function names. Stripped here with the NDK's own tool,
    // not by AGP, whose stripping quietly does nothing when it doesn't find the
    // NDK it expects; builds must come out the same everywhere (F-Droid).
    doLast {
        val ndkPath = environment["ANDROID_NDK_HOME"] as String
        val triples = mapOf("arm64-v8a" to "aarch64-linux-android", "x86_64" to "x86_64-linux-android")
        val llvmStrip = file("$ndkPath/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-strip")
        if (!llvmStrip.exists()) {
            throw GradleException("llvm-strip not found in NDK at: ${llvmStrip.absolutePath}")
        }
        targetAbis.forEach { abi ->
            val triple = triples[abi] ?: throw GradleException("Unsupported ABI: $abi")
            val libcpp = file("$ndkPath/toolchains/llvm/prebuilt/linux-x86_64/sysroot/usr/lib/$triple/libc++_shared.so")
            if (!libcpp.exists()) {
                throw GradleException("libc++_shared.so not found in NDK at: ${libcpp.absolutePath}")
            }
            val destDir = File(jniLibsDir, abi)
            destDir.mkdirs()
            libcpp.copyTo(File(destDir, "libc++_shared.so"), overwrite = true)
            println("Copied libc++_shared.so ($abi) from NDK")

            destDir.listFiles { f -> f.name.endsWith(".so") }!!.forEach { lib ->
                val exitCode = ProcessBuilder(llvmStrip.absolutePath, "--strip-debug", lib.absolutePath)
                    .inheritIO()
                    .start()
                    .waitFor()
                if (exitCode != 0) {
                    throw GradleException("llvm-strip failed on ${lib.name} (exit code $exitCode)")
                }
            }
        }
    }

    outputs.dir(jniLibsDir)
    // No input tracking — always run and let cargo's own incremental build
    // decide what to recompile (a no-op cargo invocation is fast). Without
    // this, Gradle sees unchanged outputs and skips Rust rebuilds entirely.
    outputs.upToDateWhen { false }
}

// Wire the cargo-ndk build into the Android build lifecycle
tasks.named("preBuild") {
    dependsOn(cargoNdkBuild)
}

// ---------------------------------------------------------------------------
// Model asset download task
// ---------------------------------------------------------------------------

data class ModelFile(val name: String, val sha256: String)

// The bundled GGUF goes into the model_assets asset pack so the base module
// stays under the Play Store 200 MB compressed-download limit.
val modelPackFiles = listOf(
    // Keep in sync with ModelStore.BUILTIN_MODEL_FILE.
    ModelFile("canary-1b-v2-Q8_0.gguf",
        "224f83d1bc487b3303b495a7d6874912fdece93de19d1a04b550829c30a5d289"),
)

val huggingFaceRepo = "https://huggingface.co/handy-computer/canary-1b-v2-gguf/resolve/main"

fun downloadToDir(assetsDir: File, files: List<ModelFile>) {
    assetsDir.mkdirs()
    // The app loads the single GGUF in the pack: drop any previous default.
    val wanted = files.map { it.name }.toSet()
    assetsDir.listFiles { f -> f.name.endsWith(".gguf", ignoreCase = true) && f.name !in wanted }
        ?.forEach { stale ->
            println("  ✗ removing old bundled model ${stale.name}")
            stale.delete()
        }
    files.forEach { model ->
        val destFile = File(assetsDir, model.name)
        if (destFile.exists() && model.sha256.isNotEmpty()) {
            val digest = MessageDigest.getInstance("SHA-256")
            FileInputStream(destFile).use { fis ->
                val buf = ByteArray(8192)
                var read: Int
                while (fis.read(buf).also { read = it } != -1) {
                    digest.update(buf, 0, read)
                }
            }
            val hash = digest.digest().joinToString("") { "%02x".format(it) }
            if (hash == model.sha256) {
                println("  ✓ ${model.name} already downloaded and verified")
                return@forEach
            } else {
                println("  ✗ ${model.name} checksum mismatch, re-downloading...")
                destFile.delete()
            }
        }

        if (!destFile.exists()) {
            println("  ↓ Downloading ${model.name}...")
            val downloadUrl = "$huggingFaceRepo/${model.name}?download=true"
            val proc = ProcessBuilder("curl", "-L", "-f", "-o", destFile.absolutePath, downloadUrl)
                .inheritIO()
                .start()
            val exitCode = proc.waitFor()
            if (exitCode != 0) {
                throw GradleException("Failed to download ${model.name} (curl exit code $exitCode)")
            }

            if (model.sha256.isNotEmpty()) {
                val digest = MessageDigest.getInstance("SHA-256")
                FileInputStream(destFile).use { fis ->
                    val buf = ByteArray(8192)
                    var read: Int
                    while (fis.read(buf).also { read = it } != -1) {
                        digest.update(buf, 0, read)
                    }
                }
                val hash = digest.digest().joinToString("") { "%02x".format(it) }
                if (hash != model.sha256) {
                    throw GradleException(
                        "Checksum verification failed for ${model.name}:\n" +
                        "  Expected: ${model.sha256}\n" +
                        "  Got:      $hash"
                    )
                }
                println("  ✓ ${model.name} verified")
            }
        }
    }
}

val downloadModels by tasks.registering {
    description = "Download the built-in speech model (GGUF)"
    group = "build"

    // The GGUF -> asset pack (separate install-time delivery)
    val packAssetsDir = rootProject.file("model_assets/src/main/assets/builtin-model")

    outputs.dir(packAssetsDir)

    doLast {
        downloadToDir(packAssetsDir, modelPackFiles)
    }
}

// TinyASR, the small model for Bulgarian (GPL-3.0-or-later). Published gzipped;
// stored unzipped, since the APK compresses its assets itself.
// Keep the name in sync with ModelStore.TINY_MODEL_FILE.
val tinyModel = ModelFile("tinyasr-bg.tzf",
    "e368b3d48c6cf6d33f7b601eda3eed32c29240ac84ee03950daedcc41e4f9eb3")
val tinyModelUrl = "https://raw.githubusercontent.com/dkaraush/tinyasr/" +
    "39021c5372df3d311c9968583c60331e03ab097b/models/bg-sr-hr-bs-sl-mk.tzf.gz"

val downloadTinyModel by tasks.registering {
    description = "Download the TinyASR speech model"
    group = "build"

    val dest = rootProject.file("model_assets/src/main/assets/bundled-models/${tinyModel.name}")
    outputs.dir(dest.parentFile)

    doLast {
        fun hash() = MessageDigest.getInstance("SHA-256").digest(dest.readBytes())
            .joinToString("") { "%02x".format(it) }
        if (dest.exists() && hash() == tinyModel.sha256) return@doLast
        dest.parentFile.mkdirs()
        val gz = File(temporaryDir, "model.gz")
        val exitCode = ProcessBuilder("curl", "-L", "-f", "-o", gz.absolutePath, tinyModelUrl)
            .inheritIO().start().waitFor()
        if (exitCode != 0) {
            throw GradleException("Failed to download ${tinyModel.name} (curl exit code $exitCode)")
        }
        GZIPInputStream(gz.inputStream()).use { input ->
            dest.outputStream().use { input.copyTo(it) }
        }
        gz.delete()
        if (hash() != tinyModel.sha256) {
            dest.delete()
            throw GradleException("Checksum verification failed for ${tinyModel.name}")
        }
    }
}

// Only the standard flavor bundles the models; fdroid builds never download them.
tasks.matching { it.name.matches(Regex("preStandard\\w*Build")) }.configureEach {
    dependsOn(downloadModels, downloadTinyModel)
}
