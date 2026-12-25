#!/usr/bin/env bb
;; Shapes. "quoted ( in a comment.
(ns ^{:doc "Shapes ) here"} demo.shapes
  "Docstring (defn not-me [])"
  (:require [clojure.string :as str]
            [clojure.spec.alpha :as s])
  (:import (java.util Date)))

(def ^:private max-sides 0xFF)
(def ^{:doc "d" :dynamic true} *scale* 1.5e-3)
(def ^String prefix "a\"(")
(defonce registry (atom {}))
(declare area helper)

(s/def ::sides (s/and int? pos?))
(s/def :demo.shapes/name string?)

(defprotocol Shape
  "Shapes."
  :extend-via-metadata true
  (area [this] "Area (m2)")
  (^String describe! [this] [this opts]))

(definterface Named
  (^String getName []))

(defrecord Circle [radius ^:unused ^String label]
  Shape
  (area [_] (* 22/7 radius radius))
  (describe! [this] (str/join \, [this \( \" \newline \u0041]))
  Object
  (toString [_] #"a\"[(]"))

(deftype Box [^:volatile-mutable w ^long h]
  Shape
  (area [_] (* w h)))

(extend-type java.util.Date
  Shape
  (area [_] 0)
  (describe! ([this] "") ([this opts] "x")))

(extend-protocol Shape
  nil
  (area [_] nil)
  (Class/forName "[B")
  (area [b] (alength b)))

(defn ->circle
  "Makes one."
  {:added "1.0"}
  ([] (->circle 1))
  ([r] (Circle. r nil)))

(defn- valid?
  [x]
  (def not-global 1)
  (let [f #(> %1 %2) g (reify Shape (area [_] 1))]
    #_(defn discarded [])
    (f x 'quoted)))

^:deprecated
(defn old+new* [& xs] `(defn ~'x [] ~@xs))

(defmacro with-shape [[s init] & body]
  `(let [~s ~init] (def ~(symbol "y") 1) ~@body))

(defmulti render (fn [x _] (:kind x)))
(defmethod render :circle [_ out] out)
(defmethod render [:box ::small] [_ out] out)
(defmethod print-method Circle [c ^java.io.Writer w] (.write w "c"))

#?(:clj (defn on-jvm [] 1)
   :cljs (defn on-js [] 2))

#?@(:clj [(def a 1)
          (def b #:demo{:x 1})])

(do
  (defn in-do [] 1)
  (when-not *scale*
    (def in-when 2)))

(let [secret 1]
  (defn in-let [] secret))

#_ #_ (def gone 1) (def gone-too 2)
(comment
  (def scratch 1))

(deftest area-test
  (testing "x" (def inner 1)))

(defroutes app
  (GET "/" [] "ok"))
(rum/defc page < rum/static [title] [:h1 title])
(mu/defn typed :- :int [x :- :int] x)
(default-setup app)
(defined? app)

(ns demo.other)
(def / 1)
(def last-one #inst "2020-01-01")
