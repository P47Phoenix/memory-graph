@file:JvmName("Shapes")

package com.example.shapes

import kotlin.math.PI

/** A shape. /* nested */ still a comment { */
sealed interface Shape {
    val area: Double
    fun describe(): String = "${this::class.simpleName} with area ${"%.2f".format(area)}"
}

data class Circle(val radius: Double, private var label: String = "c") : Shape {
    override val area: Double
        get() = PI * radius * radius

    constructor(diameter: Int) : this(diameter / 2.0)

    companion object {
        const val UNIT = 1.0
        fun unit() = Circle(UNIT)
    }
}

class Rect @Inject constructor(
    val w: Double,
    val h: Double,
) : Shape {
    override val area get() = w * h
    init {
        require(w >= 0) { "negative ${'$'}w: ${w}" }
    }
    inner class Corner(val x: Int)
}

enum class Color(val rgb: Int) {
    RED(0xFF0000),
    GREEN(0x00FF00) {
        override fun label() = "g"
    },
    BLUE(0x0000FF);

    open fun label(): String = name.lowercase()
}

object Registry {
    private val shapes = mutableListOf<Shape>()
    fun register(s: Shape) { shapes += s }
}

fun interface Visitor {
    fun visit(s: Shape)
}

typealias ShapeList<T> = List<T>

fun Rect.diagonal(): Double = kotlin.math.sqrt(w * w + h * h)

val <T> List<T>.second: T get() = this[1]

fun `area of all`(shapes: List<Shape>): Double {
    fun local() = 0
    val json = """{ "a": "${shapes.size}" }"""
    return shapes.sumOf { it.area }
}

@JvmInline
value class Meters(val value: Double)

annotation class Marker(val reason: String)
