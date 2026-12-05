--
-- PostgreSQL database dump
--

\restrict RLJrLXmSQsG2Yvh6WRIvDyfUOL2iMXpkpCgG6o6uue786C1NYizLUzOH40SFU3o

-- Dumped from database version 18.7 (Debian 18.7-1.pgdg13+5)
-- Dumped by pg_dump version 18.7 (Debian 18.7-1.pgdg13+5)

SET statement_timeout = 0;
SET lock_timeout = 0;
SET idle_in_transaction_session_timeout = 0;
SET transaction_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET check_function_bodies = false;
SET xmloption = content;
SET client_min_messages = warning;
SET row_security = off;

--
-- Name: tagged(text); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.tagged(x text) RETURNS text
    LANGUAGE sql
    AS $_$ SELECT 'tag:' || x || $q$;$q$ $_$;


--
-- Name: touch(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.touch() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  -- a body with ; and 'quotes'
  NEW.note := coalesce(NEW.note, 'none; really');
  RETURN NEW;
END;
$$;


SET default_tablespace = '';

SET default_table_access_method = heap;

--
-- Name: items; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.items (
    id integer NOT NULL,
    name text NOT NULL,
    note text,
    price numeric(10,2),
    data bytea,
    made timestamp with time zone DEFAULT now(),
    tags text[]
);


--
-- Name: TABLE items; Type: COMMENT; Schema: public; Owner: -
--

COMMENT ON TABLE public.items IS 'Items; with a semicolon';


--
-- Name: expensive; Type: VIEW; Schema: public; Owner: -
--

CREATE VIEW public.expensive AS
 SELECT name
   FROM public.items
  WHERE (price > (1)::numeric);


--
-- Name: items_id_seq; Type: SEQUENCE; Schema: public; Owner: -
--

CREATE SEQUENCE public.items_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: items_id_seq; Type: SEQUENCE OWNED BY; Schema: public; Owner: -
--

ALTER SEQUENCE public.items_id_seq OWNED BY public.items.id;


--
-- Name: orders; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.orders (
    id bigint NOT NULL,
    item integer,
    qty integer,
    CONSTRAINT orders_qty_check CHECK ((qty > 0))
);


--
-- Name: orders_id_seq; Type: SEQUENCE; Schema: public; Owner: -
--

ALTER TABLE public.orders ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME public.orders_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: items id; Type: DEFAULT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.items ALTER COLUMN id SET DEFAULT nextval('public.items_id_seq'::regclass);


--
-- Data for Name: items; Type: TABLE DATA; Schema: public; Owner: -
--

COPY public.items (id, name, note, price, data, made, tags) FROM stdin;
1	plain	it's "quoted"	1.50	\\x00ff10	2026-12-05 19:13:39.655164+00	{a,b}
2	tabs	tab\there\nnewline and \\ backslash	2.00	\\xdeadbeef	2026-12-05 19:13:39.655164+00	{}
3	unicode	naïve café — ✓ 漢字	\N	\N	2026-12-05 19:13:39.655164+00	\N
4	semi	a;b; -- not a comment /* nor this */ $$ dollar	3.00	\N	2026-12-05 19:13:39.655164+00	\N
\.


--
-- Data for Name: orders; Type: TABLE DATA; Schema: public; Owner: -
--

COPY public.orders (id, item, qty) FROM stdin;
1	1	2
2	2	5
\.


--
-- Name: items_id_seq; Type: SEQUENCE SET; Schema: public; Owner: -
--

SELECT pg_catalog.setval('public.items_id_seq', 4, true);


--
-- Name: orders_id_seq; Type: SEQUENCE SET; Schema: public; Owner: -
--

SELECT pg_catalog.setval('public.orders_id_seq', 2, true);


--
-- Name: items items_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.items
    ADD CONSTRAINT items_pkey PRIMARY KEY (id);


--
-- Name: orders orders_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.orders
    ADD CONSTRAINT orders_pkey PRIMARY KEY (id);


--
-- Name: items_name; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX items_name ON public.items USING btree (name);


--
-- Name: items items_touch; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER items_touch BEFORE INSERT ON public.items FOR EACH ROW EXECUTE FUNCTION public.touch();


--
-- Name: orders orders_item_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.orders
    ADD CONSTRAINT orders_item_fkey FOREIGN KEY (item) REFERENCES public.items(id);


--
-- PostgreSQL database dump complete
--

\unrestrict RLJrLXmSQsG2Yvh6WRIvDyfUOL2iMXpkpCgG6o6uue786C1NYizLUzOH40SFU3o

