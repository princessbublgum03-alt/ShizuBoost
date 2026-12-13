-keep class com.shizuboost.app.ShizuBoostUserService { *; }
-keep class com.shizuboost.app.ShizuBoostTileService { *; }
-keep class com.shizuboost.app.ShizuBoostAudioService { *; }
-keep class com.shizuboost.app.ShizuBoostOverlayService { *; }
-keep class com.shizuboost.app.IShizuBoostService** { *; }
-keep class rikka.shizuku.** { *; }
-dontwarn rikka.shizuku.**
-keepattributes JavascriptInterface
-keepclassmembers class * {
    @android.webkit.JavascriptInterface <methods>;
}
