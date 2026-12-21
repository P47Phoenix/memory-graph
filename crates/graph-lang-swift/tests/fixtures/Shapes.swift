import Foundation

/// A shape. /* nested */ still a comment { */
public protocol Shape: Sendable {
    associatedtype Unit
    var area: Double { get }
    func describe() -> String
}

@available(iOS 15, *)
public struct Circle: Shape, Equatable {
    public typealias Unit = Double
    public let radius: Double
    private(set) var label = "c"

    public var area: Double {
        .pi * radius * radius
    }

    public init(radius: Double) {
        self.radius = radius
    }

    init?(diameter: Int) {
        guard diameter >= 0 else { return nil }
        self.init(radius: Double(diameter) / 2)
    }

    public func describe() -> String {
        "Circle with area \(String(format: "%.2f", area)) and \("nested \("deep")")"
    }

    static func == (lhs: Circle, rhs: Circle) -> Bool { lhs.radius == rhs.radius }
}

final class Rect {
    let w: Double, h: Double
    lazy var diagonal: Double = (w * w + h * h).squareRoot()

    init(w: Double, h: Double) {
        self.w = w
        self.h = h
    }

    deinit {}

    subscript(index: Int) -> Double { index == 0 ? w : h }

    class func unit() -> Rect { Rect(w: 1, h: 1) }
}

extension Rect: Shape {
    var area: Double { w * h }
    func describe() -> String { #"Rect "\#(w)x\#(h)""# }
}

enum Color: String, CaseIterable {
    case red, green = "g"
    case blue
    indirect case mix(Color, Color)

    var hex: String {
        switch self {
        case .red: return "#f00"
        default: return "?"
        }
    }
}

actor Registry {
    private var shapes: [any Shape] = []
    func register(_ s: any Shape) { shapes.append(s) }
}

#if os(iOS)
func platformName() -> String { "iOS" }
#else
func platformName() -> String { "other" }
#endif

infix operator <*>: AdditionPrecedence

func `default`() -> Int {
    func local() {}
    let regex = #/[a-z]+"/#
    return 1
}

let shared = Registry()
