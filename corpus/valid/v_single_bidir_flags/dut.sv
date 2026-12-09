module v_single_bidir_flags (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic flag_a_in,
    input  logic flag_b_in,
    output logic flag_b_out,
    output logic flag_a_out
);
    logic a_q, b_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) a_q <= 1'b0;
        else        a_q <= flag_a_in;
    end
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) b_q <= 1'b0;
        else        b_q <= flag_b_in;
    end

    logic ab_s1, ab_s2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin ab_s1 <= 1'b0; ab_s2 <= 1'b0; end
        else        begin ab_s1 <= a_q;  ab_s2 <= ab_s1; end
    end

    logic ba_s1, ba_s2;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin ba_s1 <= 1'b0; ba_s2 <= 1'b0; end
        else        begin ba_s1 <= b_q;  ba_s2 <= ba_s1; end
    end

    assign flag_b_out = ab_s2;
    assign flag_a_out = ba_s2;
endmodule
