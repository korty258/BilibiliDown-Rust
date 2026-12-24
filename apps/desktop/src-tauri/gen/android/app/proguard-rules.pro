# Project-specific R8 / ProGuard rules for BilibiliDown (Tauri 2 Android).
#
# NOTE: The `:tauri-android` module ships its own consumer-rules.pro
# (inspected: it keeps `app.tauri.**`, `@TauriPlugin`, `@InvokeArg`, Jackson
# annotations/deserializers, etc.), so no duplicate `-keep class app.tauri.**`
# rule is required here.

# Keep metadata needed for annotations, reflection, generics and readable traces.
-keepattributes *Annotation*,Signature,InnerClasses,EnclosingMethod,SourceFile,LineNumberTable

# Tauri plugins (annotation-driven discovery) and their reflected argument classes.
-keep @app.tauri.annotation.TauriPlugin class * { *; }
-keep @app.tauri.annotation.InvokeArg class * { *; }
-keepclassmembers class * {
    @app.tauri.annotation.Command *;
    @app.tauri.annotation.PermissionCallback *;
}

# Explicitly keep the project's native plugin entry points, foreground service,
# activity, and generated Tauri/Wry bridge classes.
-keep class com.bilibilidown.rust.SessionPlugin { *; }
-keep class com.bilibilidown.rust.MediaPlugin { *; }
-keep class com.bilibilidown.rust.ShareIntentBridge { *; }
-keep class com.bilibilidown.rust.DownloadForegroundService { *; }
-keep class com.bilibilidown.rust.MainActivity { *; }
-keep class com.bilibilidown.rust.generated.** { *; }

# Jackson / Kotlin metadata reflection for `@InvokeArg` deserialization.
-keep class kotlin.Metadata { *; }
-keepclassmembers class com.bilibilidown.rust.** {
    <init>(...);
}

# Keep JNI native methods and the descriptors they reference.
-keepclasseswithmembernames,includedescriptorclasses class * {
    native <methods>;
}
