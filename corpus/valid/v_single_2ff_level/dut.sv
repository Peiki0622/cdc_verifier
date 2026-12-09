module v_single_2ff_level (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_a_n,
    input  logic rst_b_n,
    input  logic d_in,
    input  logic alt_in,
    input  logic sel_in,
    input  logic local_en,
    output logic q_out,
    output logic dbg_q
);
    logic sig_a, alt_a, sel_a;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            sig_a <= 1'b0;
            alt_a <= 1'b0;
            sel_a <= 1'b0;
        end else begin
            sig_a <= d_in;
            alt_a <= alt_in;
            sel_a <= sel_in;
        end
    end

    (* ASYNC_REG = "TRUE" *) logic sig_sync1;
    (* ASYNC_REG = "TRUE" *) logic sig_sync2;

    //@mut-begin site=latch_cap id=sig clk=clk_b q=sig_sync1 src=sig_a
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) sig_sync1 <= 1'b0;
        else          sig_sync1 <= sig_a; //@mut site=sync_s1 id=sig dst=sig_sync1 src=sig_a alt=alt_a sel=sel_a
    end
    //@mut-end

    always_ff @(posedge clk_b or negedge rst_b_n) begin //@mut site=s2_edge id=sig clk=clk_b
        if (!rst_b_n) sig_sync2 <= 1'b0;
        else          sig_sync2 <= sig_sync1; //@mut site=sync_s2 id=sig dst=sig_sync2 s1=sig_sync1 src=sig_a mask=local_en en=alt_a
    end

    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) dbg_q <= 1'b0;
        else          dbg_q <= local_en; //@mut site=s1_fanout id=sig dst=dbg_q s1=sig_sync1 local=local_en src_clk=clk_a
    end

    assign q_out = sig_sync2;
endmodule
