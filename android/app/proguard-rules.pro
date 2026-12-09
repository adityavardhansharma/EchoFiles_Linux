# Keep JNA & UniFFI native bridge signatures intact under R8 full mode.
-keep class com.sun.jna.** { *; }
-keep class * implements com.sun.jna.** { *; }
-keep class app.echoconnect.core.** { *; }
-dontwarn java.awt.**
-dontwarn com.sun.jna.**
