// Seed fixture for SemanticsDifferentialTest: single-threaded language semantics the transformer must preserve.

import java.util.ArrayList;
import java.util.List;
import java.util.function.Function;
import java.util.function.IntBinaryOperator;
import java.util.function.Supplier;

public class BasicLanguageSemantics {
    static final List<String> INIT_ORDER = new ArrayList<String>();

    static class Parent {
        static {
            INIT_ORDER.add("Parent.<clinit>");
        }

        int field = 1;

        Parent() {
            INIT_ORDER.add("Parent.<init>");
        }
    }

    static class Child extends Parent {
        static {
            INIT_ORDER.add("Child.<clinit>");
        }

        Child() {
            super();
            INIT_ORDER.add("Child.<init>");
        }
    }

    static class Holder {
        Parent ref;
    }

    interface Greeter {
        String name();

        default String greet() {
            return "hello " + name();
        }
    }

    class Inner {
        int read() {
            return outerValue * 2;
        }
    }

    int outerValue = 21;
    static final StringBuilder TRACE = new StringBuilder();

    static int finallyOrder() {
        try {
            TRACE.append("try;");
            return 1;
        } finally {
            TRACE.append("finally;");
        }
    }

    static int nestedFinally() {
        int x = 0;
        try {
            try {
                x += 1;
                throw new IllegalArgumentException("inner");
            } finally {
                x += 10;
            }
        } catch (IllegalArgumentException e) {
            x += 100;
        } finally {
            x += 1000;
        }
        return x;
    }

    static String classify(String s) {
        switch (s) {
            case "alpha":
                return "first";
            case "beta":
                return "second";
            case "Aa": // same hashCode as "BB"
                return "Aa-branch";
            case "BB":
                return "BB-branch";
            default:
                return "other";
        }
    }

    static int twice(int v) {
        return v * 2;
    }

    public static void main(String[] args) {
        // Exceptions thrown and caught.
        Holder h = new Holder();
        String r;
        try {
            r = "value " + h.ref.field;
        } catch (NullPointerException e) {
            r = "NPE";
        }
        System.out.println("SEMDIFF null field " + r);
        int[] arr = new int[3];
        try {
            arr[args.length + 3] = 1;
            r = "stored";
        } catch (ArrayIndexOutOfBoundsException e) {
            r = "AIOOBE";
        }
        System.out.println("SEMDIFF array " + r);
        Object o = "a string";
        try {
            Integer i = (Integer) o;
            r = "cast " + i;
        } catch (ClassCastException e) {
            r = "CCE";
        }
        System.out.println("SEMDIFF cast " + r);
        try {
            r = "div " + (10 / args.length);
        } catch (ArithmeticException e) {
            r = "ArithmeticException " + e.getMessage();
        }
        System.out.println("SEMDIFF div " + r);
        try {
            throw new UnsupportedOperationException("custom");
        } catch (RuntimeException e) {
            System.out.println("SEMDIFF rethrow " + e.getClass().getSimpleName() + " " + e.getMessage());
        }

        // String switch, including a hash collision.
        System.out.println("SEMDIFF switch " + classify("alpha") + " " + classify("beta") + " " + classify("Aa")
                + " " + classify("BB") + " " + classify("gamma"));

        // Lambdas and method references (non-serializable, no hashCode on null).
        Function<Integer, Integer> doubler = BasicLanguageSemantics::twice;
        IntBinaryOperator add = (a, b) -> a + b;
        Supplier<String> sup = () -> "supplied";
        Function<String, Integer> len = String::length;
        System.out.println("SEMDIFF lambdas " + doubler.apply(21) + " " + add.applyAsInt(2, 3) + " " + sup.get()
                + " " + len.apply("four"));

        // Inner and anonymous classes.
        BasicLanguageSemantics outer = new BasicLanguageSemantics();
        BasicLanguageSemantics.Inner inner = outer.new Inner();
        Greeter g = new Greeter() {
            @Override
            public String name() {
                return "anon";
            }
        };
        System.out.println("SEMDIFF inner " + inner.read() + " default " + g.greet());

        // Static init order.
        new Child();
        System.out.println("SEMDIFF init order " + INIT_ORDER);

        // try/finally ordering.
        int f = finallyOrder();
        System.out.println("SEMDIFF finally " + f + " " + TRACE + " nested " + nestedFinally());

        // Integer and long overflow, char arithmetic, floating point.
        int big = Integer.MAX_VALUE;
        long bigL = Long.MAX_VALUE;
        System.out.println("SEMDIFF overflow " + (big + 1) + " " + (bigL + 1) + " " + Math.abs(Integer.MIN_VALUE)
                + " " + (char) ('a' + 1) + " " + (0.1 + 0.2) + " " + (int) 3.99 + " " + (-7 / 2) + " " + (-7 % 2));

        // Identity and equality.
        String s1 = "inter" + "ned";
        String s2 = new String("interned");
        System.out.println("SEMDIFF strings " + (s1 == "interned") + " " + (s1 == s2) + " " + s1.equals(s2)
                + " " + (s2.intern() == s1) + " " + "abc".hashCode());
    }
}
