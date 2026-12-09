package app.echoconnect.ui

import androidx.compose.foundation.*
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.*
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.*
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.vector.PathParser
import androidx.compose.ui.semantics.*
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.*
import androidx.compose.ui.unit.*
import app.echoconnect.R

val Mono = FontFamily(Font(R.font.jetbrains_mono), Font(R.font.jetbrains_mono_bold, FontWeight.Bold))
val LocalTokens = staticCompositionLocalOf { THEMES.getValue("echo") }
@Composable fun token(name: String): Color = Color(LocalTokens.current[name] ?: THEMES.getValue("echo").getValue(name))

@Composable fun EchoTheme(tokens: Map<String, Long>, content: @Composable () -> Unit) {
    CompositionLocalProvider(LocalTokens provides tokens) {
        val scheme = darkColorScheme(primary = token("accent"), onPrimary = token("on-accent"), background = token("bg"), onBackground = token("ink"), surface = token("bg-raised"), onSurface = token("ink"), outline = token("line-strong"), error = token("danger"))
        MaterialTheme(colorScheme = scheme, typography = Typography(bodyLarge = TextStyle(fontFamily = Mono, fontSize = 15.sp, lineHeight = 22.sp), bodyMedium = TextStyle(fontFamily = Mono, fontSize = 13.sp, lineHeight = 18.sp), labelLarge = TextStyle(fontFamily = Mono, fontSize = 15.sp, fontWeight = FontWeight.Bold)), content = content)
    }
}
@Composable fun Txt(text: String, muted: Boolean = false, size: Int = 15, bold: Boolean = false, modifier: Modifier = Modifier) {
    Text(text, modifier, color = token(if (muted) "ink-muted" else "ink"), fontFamily = Mono, fontSize = size.sp, lineHeight = (size + 7).sp, fontWeight = if (bold) FontWeight.Bold else FontWeight.Normal)
}
@Composable fun Label(text: String) { Text(text.uppercase(), color = token("ink-muted"), fontFamily = Mono, fontSize = 11.sp, fontWeight = FontWeight.Bold, letterSpacing = 0.88.sp, modifier = Modifier.padding(top = 8.dp, bottom = 4.dp)) }
@Composable fun Glyph(name: String, description: String? = null, color: Color = token("ink-muted"), size: Int = 20) {
    val paths = remember(name) { GLYPHS[name].orEmpty().map { PathParser().parsePathString(it).toPath() } }
    Canvas(Modifier.size(size.dp).semantics { if (description != null) contentDescription = description }) {
        val s = this.size.width / 24f
        drawContext.canvas.save(); drawContext.canvas.scale(s, s)
        paths.forEach { drawPath(it, color, style = Stroke(2f, cap = StrokeCap.Round, join = StrokeJoin.Round)) }
        drawContext.canvas.restore()
    }
}
@Composable fun Action(label: String, primary: Boolean = false, enabled: Boolean = true, icon: String? = null, onClick: () -> Unit) {
    val bg = token(if (primary) "accent" else "bg-raised")
    val ink = token(if (primary) "on-accent" else "ink")
    Row(Modifier.fillMaxWidth().heightIn(min = 48.dp).alpha(if (enabled) 1f else .45f).background(bg, RoundedCornerShape(4.dp)).border(1.dp, token(if (primary) "accent" else "line-strong"), RoundedCornerShape(4.dp)).clickable(enabled = enabled, role = Role.Button, onClick = onClick).padding(12.dp), horizontalArrangement = Arrangement.Center, verticalAlignment = Alignment.CenterVertically) {
        if (icon != null) { Glyph(icon, color = ink); Spacer(Modifier.width(8.dp)) }
        Text(label, color = ink, fontFamily = Mono, fontSize = 15.sp, fontWeight = FontWeight.Bold)
    }
}
@Composable fun Group(content: @Composable ColumnScope.() -> Unit) {
    Column(Modifier.fillMaxWidth().background(token("bg-raised"), RoundedCornerShape(4.dp)).border(1.dp, token("line"), RoundedCornerShape(4.dp)).padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp), content = content)
}
@Composable fun Setting(title: String, detail: String, checked: Boolean, change: (Boolean) -> Unit) {
    Row(Modifier.fillMaxWidth().heightIn(min = 72.dp), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) { Txt(title); Txt(detail, muted = true, size = 13) }
        Switch(checked, change, Modifier.semantics { contentDescription = title }, colors = SwitchDefaults.colors(checkedThumbColor = token("on-accent"), checkedTrackColor = token("accent")))
    }
}
@Composable fun Pill(text: String, tone: String = "success") {
    Text(text, color = token("$tone-ink"), fontFamily = Mono, fontSize = 12.sp, modifier = Modifier.background(token("$tone-soft"), RoundedCornerShape(2.dp)).border(1.dp, token(tone), RoundedCornerShape(2.dp)).padding(horizontal = 8.dp, vertical = 4.dp))
}
@Composable fun Field(value: String, label: String, change: (String) -> Unit) {
    OutlinedTextField(value, change, Modifier.fillMaxWidth(), label = { Txt(label, muted = true, size = 13) }, textStyle = TextStyle(fontFamily = Mono, color = token("ink"), fontSize = 15.sp), shape = RoundedCornerShape(4.dp), singleLine = true)
}
@Composable fun LaptopDrawing() {
    val ground = token("bg-sunken"); val shell = token("icon-slate-deep"); val screen = token("bg"); val accent = token("accent"); val line = token("line"); val folder = token("icon-folder")
    Canvas(Modifier.fillMaxWidth().height(150.dp).background(ground).semantics { contentDescription = "EchoFiles on your laptop" }) {
        val w = size.width * .66f; val h = size.height * .68f; val x = (size.width - w) / 2; val y = size.height * .12f
        drawRect(shell, Offset(x - 5, y - 5), Size(w + 10, h + 10)); drawRect(screen, Offset(x, y), Size(w, h))
        drawRect(accent, Offset(x, y), Size(w, 3f)); drawRect(line, Offset(x + w * .24f, y + 8), Size(1f, h - 12))
        repeat(4) { drawRect(line, Offset(x + 9, y + 15 + it * h * .14f), Size(w * .15f, 3f)) }
        repeat(6) { val fx = x + w * .3f + (it % 3) * w * .22f; val fy = y + h * .2f + (it / 3) * h * .4f; drawRect(folder, Offset(fx, fy), Size(w * .12f, h * .18f)) }
        drawRect(shell, Offset(x - w * .12f, y + h + 10), Size(w * 1.24f, 6f))
    }
}
