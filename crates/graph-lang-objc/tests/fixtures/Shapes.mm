//  Shapes.mm
#import <Foundation/Foundation.h>
#include "box.h"
@import UIKit;

NS_ASSUME_NONNULL_BEGIN

#define SHAPE_MAX 10
#define SQUARE(x) ((x) * \
                   (x))

extern NSString *const kShapeExtern;
FOUNDATION_EXPORT NSString *const kShapeExported;
NSString *const kShapeName = @"sh\"ape // no";
static const CGFloat kInset = 1'000.5;
static NSInteger counter = 'TEXT';

@class Later, Other;
@protocol Forward;

typedef NS_ENUM(NSInteger, ShapeKind) {
    ShapeKindNone = 0,
    ShapeKindBox NS_SWIFT_NAME(box) = 1 << 1,
};
typedef void (^ShapeBlock)(id _Nullable shape, NSError *error);
typedef struct { int w; int h; } ShapeSize;
struct ShapePoint { CGFloat x, y; };

@protocol Shape <NSObject>
@required
- (double)area;
@optional
- (void)shape:(id<Shape>)shape didScale:(CGFloat)by __attribute__((unused));
@property (nonatomic, readonly) NSInteger sides;
@end

/// A box.
__attribute__((visibility("default")))
@interface Box<__covariant T> : NSObject <Shape, NSCopying>
{
    @private
    int _secret;
}
@property (nonatomic, copy, nullable) NSString *title, *subtitle;
@property (nonatomic, copy) void (^onTap)(Box *box);
@property (class, readonly) NSDictionary<NSString *, id> *map API_AVAILABLE(ios(9.0));
@property (nonatomic, assign, getter=isOpen) BOOL open;
+ (instancetype)boxWithSize:(CGSize)size;
- (instancetype)initWithFrame:(CGRect)frame style:(NSInteger)style NS_DESIGNATED_INITIALIZER;
- (void)log:(NSString *)format, ... NS_FORMAT_FUNCTION(1,2);
- init;
- foo::(int)a;
@end

@interface Box ()
@property (weak) id<Shape> delegate;
@end

@interface Box (Drawing)
- (void)draw;
@end

namespace shapes {
template <typename T> class Holder {
public:
    Holder(T v) : value(v) {}
    T get() const { return value; }
private:
    T value;
};
int Outer::total() { return 1; }
}

static CGFloat Scale(CGFloat x) {
    return x * 2;
}

@implementation Box {
    NSInteger _count;
}
@synthesize title = _title;
@dynamic open;

static NSString *const kBoxKey = @"box";
static NSArray *defaults = @[@"a", @(SHAPE_MAX * 2), @{@"b": @1}];

static void Helper(void) { NSLog(@"}", @selector(draw), @[@"{"]); }

#pragma mark - Life

+ (instancetype)boxWithSize:(CGSize)size
{
    return [[self alloc] initWithFrame:(CGRect){.size = size} style:0];
}

- (instancetype)initWithFrame:(CGRect)frame style:(NSInteger)style {
#if DEBUG
    if (style) {
#else
    if (!style) {
#endif
        dispatch_async(q, ^{ [self draw]; });
    }
    SEL s = @selector(shape:didScale:);
    @autoreleasepool { @try { a - b; } @catch (NSException *e) { } }
    return self;
}

- (double)area; {
    return R"x(})" @end)x"[0];
}
@end

@implementation Box (Drawing)
- (void)draw { }
@end

int main(int argc, char *argv[]) {
    return 0;
}
NS_ASSUME_NONNULL_END
