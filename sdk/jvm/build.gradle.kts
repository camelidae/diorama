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
}

kotlin {
    jvmToolchain(17)
    sourceSets {
        main {
            kotlin.srcDir("src/generated/kotlin")
        }
    }
}

sourceSets {
    main {
        resources.srcDir("src/main/resources")
    }
}

java {
    withSourcesJar()
}

publishing {
    publications {
        create<MavenPublication>("maven") {
            from(components["java"])
            artifactId = "ryd-sdk"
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
