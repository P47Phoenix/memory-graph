<?php
declare(strict_types=1);

namespace App\Shapes;

use App\Contracts\{Drawable, Sized};
use function App\helpers\clamp;

const VERSION = '1.0', DEBUG = false;

define('SHAPES_LOADED', true);

interface HasArea
{
    const UNITS = 'cm';

    public function area(): float;
}

trait Describes
{
    protected ?string $label = null;

    public function describe(): string
    {
        return "A {$this->name()} of area {$this->area()} }";
    }

    abstract public function name(): string;
}

#[Attribute]
final class Tag
{
    public function __construct(public readonly string $value = '{') {}
}

enum Color: string implements Sized
{
    case Red = 'red';
    case Green = 'green';

    const DEFAULT = self::Red;

    public static function fromHex(string $hex): self
    {
        return match ($hex) {
            '#f00' => self::Red,
            default => self::Green,
        };
    }
}

abstract class Shape implements HasArea
{
    use Describes {
        describe as protected baseDescribe;
    }

    public const SIDES = 0;
    private static int $count = 0, $made = 0;
    var $legacy;

    public function __construct(
        protected string $title,
        #[Tag('}')] private Color $color = Color::Red,
        int $ignored = 0,
    ) {
        self::$count++;
    }

    abstract public function area(): float;

    public function name(): string
    {
        $class = static::class;
        return <<<TXT
            Shape {$class} with "quotes" and a brace }
            TXT;
    }

    public static function count(): int { return self::$count; }
}

class Circle extends Shape
{
    public function __construct(private float $radius)
    {
        parent::__construct('circle');
    }

    public function area(): float
    {
        return M_PI * $this->radius ** 2; // not a regex: / 2 /
    }

    public function &list(): array { static $l = []; return $l; }
}

function make(string $kind, float ...$args): Shape
{
    $factory = function () use ($kind) { return new Circle(1.0); };
    return $factory();
}

if (!function_exists('shape_helper')) {
    function shape_helper(): string
    {
        return 'it\'s';
    }
}

return new class extends Shape {
    public function area(): float { return 0.0; }
};
?>
<p class="footer">function not_php() { }</p>
