plugins {
    kotlin("jvm") version "2.1.10"
    `maven-publish`
}

group = "io.heimsbru"
version = providers.gradleProperty("sdkVersion")
    .orElse(providers.environmentVariable("SDK_VERSION"))
    .getOrElse("0.1.0-SNAPSHOT")

repositories {
    mavenCentral()
}

dependencies {
    implementation("net.java.dev.jna:jna:5.15.0")
    implementation("io.airlift:aircompressor:2.0.2")
    testImplementation("org.junit.jupiter:junit-jupiter:5.11.4")
    testRuntimeOnly("org.junit.platform:junit-platform-launcher")
}

kotlin {
    compilerOptions {
        jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
    }
    sourceSets {
        main {
            kotlin.srcDir("src/generated/kotlin")
        }
    }
}

java {
    sourceCompatibility = JavaVersion.VERSION_17
    targetCompatibility = JavaVersion.VERSION_17
    withSourcesJar()
}

val nativePlatforms = listOf("linux-x86_64", "linux-aarch64", "macos-aarch64")

val nativeJarTasks = nativePlatforms.associateWith { platform ->
    val taskSuffix = platform.split("-", "_").joinToString("") { part ->
        part.replaceFirstChar { it.uppercaseChar() }
    }
    val nativeDir = layout.buildDirectory.dir("native/$platform")
    tasks.register<Jar>("nativeJar$taskSuffix") {
        group = "build"
        description = "Packages zstd-compressed native library for $platform"
        archiveClassifier.set(platform)
        entryCompression = ZipEntryCompression.STORED
        onlyIf {
            val dir = nativeDir.get().asFile
            dir.isDirectory && (dir.listFiles()?.isNotEmpty() == true)
        }
        from(nativeDir) {
            into("ryd-native/$platform")
        }
    }
}

tasks.named("assemble") {
    dependsOn(nativeJarTasks.values)
}

val stageTestNativeResources by tasks.registering(Sync::class) {
    val nativeRoot = layout.buildDirectory.dir("native")
    onlyIf { nativeRoot.get().asFile.isDirectory }
    from(nativeRoot) {
        into("ryd-native")
    }
    into(layout.buildDirectory.dir("test-native-resources"))
}

tasks.test {
    dependsOn(stageTestNativeResources)
    classpath += files(layout.buildDirectory.dir("test-native-resources"))
    useJUnitPlatform()
    testLogging {
        events("passed", "skipped", "failed")
    }
}

publishing {
    publications {
        create<MavenPublication>("maven") {
            from(components["java"])
            artifactId = "ryd-sdk"
            nativeJarTasks.forEach { (platform, jarTask) ->
                val dir = layout.buildDirectory.dir("native/$platform").get().asFile
                if (dir.isDirectory && (dir.listFiles()?.isNotEmpty() == true)) {
                    artifact(jarTask)
                }
            }
            pom {
                name.set("ryd-sdk")
                description.set("UniFFI-backed embedded Kubernetes cluster SDK for JVM/Kotlin")
                url.set("https://github.com/heimsbru/ryd")
            }
        }
    }
    repositories {
        maven {
            name = "GitHubPackages"
            url = uri("https://maven.pkg.github.com/heimsbru/ryd")
            credentials {
                username = System.getenv("GITHUB_ACTOR") ?: ""
                password = System.getenv("GITHUB_TOKEN") ?: ""
            }
        }
    }
}
