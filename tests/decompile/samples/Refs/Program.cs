// 逆コンパイルの確かめ（tests/decompile/roundtrip.ps1）の見本: ref とスパン、捕まえた変数、例外フィルターの代入、箱に入った値型。
using System;
using System.Collections;
using System.Collections.Generic;
using System.Linq;
using System.Linq.Expressions;

namespace Samples
{
    public interface ISource<out T>
    {
        T Next();
    }

    public interface ISink<in T>
    {
        void Put(T value);
    }

    public class Words : ISource<string>, ISink<object>
    {
        private string last = "none";
        public string Next() => last;
        public void Put(object value) => last = "put " + value;
    }

    public struct Counter : IComparable, IDisposable
    {
        public int Value;
        public static int Closed;
        int IComparable.CompareTo(object other) => Value.CompareTo(((Counter)other).Value);
        public void Dispose() => Closed++;
    }

    public class Outer<T>
    {
        public class Inner<U>
        {
        }
    }

    public static class Program
    {
        private static int[] numbers = { 3, 1, 2 };
        private static readonly Counter shared = new Counter { Value = 9 };

        private static ref int Largest(int[] values)
        {
            ref int best = ref values[0];
            for (int i = 1; i < values.Length; i++)
            {
                if (values[i] > best)
                {
                    best = ref values[i];
                }
            }
            return ref best;
        }

        private static int Sum(in Counter a, in Counter b) => a.Value + b.Value;

        private static string Reason(Exception error) => error.Message.StartsWith("known") ? error.Message.ToUpperInvariant() : null;

        // フィルターの中で代入し、ハンドラーでも読む変数。
        private static string Filter(string message)
        {
            string reason = null;
            try
            {
                try
                {
                    throw new InvalidOperationException(message);
                }
                catch (InvalidOperationException e) when ((reason = Reason(e)) != null)
                {
                    return "caught " + reason;
                }
            }
            catch (Exception e)
            {
                return "other " + e.Message + (reason == null);
            }
        }

        private static string Run(Action action)
        {
            action();
            return "ran";
        }

        // 外の本体に出てこない、捕まえた変数。
        private static string OnlyInLambda(string text)
        {
            int length;
            string ran = Run(() =>
            {
                length = text.Length;
                Console.WriteLine(length);
            });
            return ran + text;
        }

        private static string LocalInUsing(int start)
        {
            using (var counter = new Counter { Value = start })
            {
                int Add(int n) => counter.Value + n;
                return Add(1) + "," + Add(2);
            }
        }

        private static string Compare(Counter a, Counter b)
            => ((IComparable)a).CompareTo(b) + " " + ((DateTime?)new DateTime(2020, 1, 2))?.Year + " " + ((object)5 as int?)?.ToString();

        private static string Reset(List<int> list)
        {
            IEnumerator items = list.GetEnumerator();
            items.MoveNext();
            items.Reset();
            items.MoveNext();
            return items.Current.ToString();
        }

        private static string Anonymous(int n)
        {
            var found = new[] { new { Id = 1 }, new { Id = 2 } }.FirstOrDefault(x => x.Id == n);
            return found == null ? "missing" : "id " + found.Id;
        }

        private static string Types() => typeof(Outer<int>.Inner<string>).GetGenericArguments().Length + " " + typeof(Outer<>.Inner<>).Name;

        private static unsafe int FirstByte(ref byte value)
        {
            fixed (byte* p = &value)
            {
                return p[0] + p[1];
            }
        }

        private static string Tree(int limit)
        {
            Expression<Func<int, bool>> test = n => n < limit;
            return test.Compile()(3) + " " + test.Body.NodeType;
        }

#if NET
        private static string Quote(string text, char quote) => quote + text + quote;

        private static int Spans(int n)
        {
            Span<int> buffer = stackalloc int[4];
            ReadOnlySpan<int> data = [10, 20, 30];
            buffer[0] = n;
            Span<int> rest = buffer.Slice(1);
            rest[0] = data[1];
            ref readonly int head = ref data[0];
            return buffer[0] + buffer[1] + head;
        }
#endif

        public static int Main()
        {
            Largest(numbers) = 7;
            Console.WriteLine(string.Join(",", numbers) + " " + Sum(shared, new Counter { Value = 2 }));
            Console.WriteLine(Filter("known bad") + " " + Filter("odd"));
            Console.WriteLine(OnlyInLambda("abc") + " " + LocalInUsing(4) + " " + Counter.Closed);
            Console.WriteLine(Compare(new Counter { Value = 1 }, new Counter { Value = 5 }) + " " + Reset(new List<int> { 8, 9 }));
            Console.WriteLine(Anonymous(2) + " " + Anonymous(5) + " " + Types() + " " + Tree(4));
            byte[] bytes = { 5, 6 };
            Console.WriteLine(FirstByte(ref bytes[0]));
            ISource<object> source = new Words();
            ISink<string> sink = (ISink<string>)source;
            sink.Put("x");
            Console.WriteLine(source.Next());
#if NET
            Console.WriteLine(Quote("q", '\'') + " " + Spans(1));
#endif
            return 0;
        }
    }
}
