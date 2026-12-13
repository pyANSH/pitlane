import java.util.Properties

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.android)
    alias(libs.plugins.kotlin.compose)
}

// The phone app carries Forge's own version, so a release is one number everywhere.
val forgeVersion = Regex("""^version\s*=\s*"([0-9.]+)"""", RegexOption.MULTILINE).find(rootDir.resolve("../../Cargo.toml").readText())!!.groupValues[1]
val forgeCode = forgeVersion.split(".").map { it.toInt() }.let { (it[0] * 1_000_000 + it[1] * 1_000 + it.getOrElse(2) { 0 }) * 10 }

// Release key: PITLANE_SIGNING=<properties file with storeFile, storePassword, keyAlias, keyPassword>.
// Without it the release build is signed with this computer's Android debug key.
val releaseSigning: Properties? = System.getenv("PITLANE_SIGNING")?.let { p ->
    Properties().apply { File(p).inputStream().use { load(it) } }
}
val debugKeystore = File("${System.getProperty("user.home")}/.android/debug.keystore")

android {
    namespace = "dev.forge.phone"
    compileSdk = 36
    defaultConfig {
        applicationId = "dev.forge.phone"
        minSdk = 29
        targetSdk = 35
        versionCode = forgeCode
        versionName = forgeVersion
    }
    signingConfigs {
        create("local") {
            storeFile = debugKeystore
            storePassword = "android"
            keyAlias = "androiddebugkey"
            keyPassword = "android"
        }
        val rs = releaseSigning
        if (rs != null) {
            create("release") {
                storeFile = File(rs.getProperty("storeFile"))
                storePassword = rs.getProperty("storePassword")
                keyAlias = rs.getProperty("keyAlias")
                keyPassword = rs.getProperty("keyPassword")
            }
        }
    }
    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            signingConfig = signingConfigs.getByName(if (releaseSigning != null) "release" else "local")
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    androidResources { localeFilters += listOf("en") }
    packaging {
        dex { useLegacyPackaging = true }
        resources.excludes += listOf("META-INF/*.version", "META-INF/**/LICENSE*", "META-INF/**/NOTICE*", "kotlin/**", "DebugProbesKt.bin")
    }
    dependenciesInfo { includeInApk = false; includeInBundle = false }
    buildFeatures { compose = true }
    testOptions { unitTests.isReturnDefaultValues = true }
}

kotlin { jvmToolchain(17) }

dependencies {
    implementation(libs.core.ktx)
    implementation(libs.activity.compose)
    implementation(platform(libs.compose.bom))
    implementation(libs.compose.ui)
    implementation(libs.compose.foundation)
    implementation(libs.compose.material3)
    implementation(libs.lifecycle.runtime.compose)
    implementation(libs.code.scanner)
    testImplementation(libs.junit)
    testImplementation("org.json:json:20240303")
}
