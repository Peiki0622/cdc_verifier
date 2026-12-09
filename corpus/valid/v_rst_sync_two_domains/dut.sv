module v_rst_sync_two_domains (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_a,
    input  logic d_b,
    input  logic clr_b,
    output logic q_a,
    output logic q_b
);
    logic rst_a_s1, rst_a_s2;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin rst_a_s1 <= 1'b0; rst_a_s2 <= 1'b0; end
        else        begin rst_a_s1 <= 1'b1; rst_a_s2 <= rst_a_s1; end
    end

    logic rst_b_s1, rst_b_s2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin rst_b_s1 <= 1'b0; rst_b_s2 <= 1'b0; end
        else        begin rst_b_s1 <= 1'b1; rst_b_s2 <= rst_b_s1; end
    end

    always_ff @(posedge clk_a or negedge rst_a_s2) begin
        if (!rst_a_s2) q_a <= 1'b0;
        else           q_a <= d_a;
    end

    logic clr_b_q;
    always_ff @(posedge clk_b or negedge rst_b_s2) begin
        if (!rst_b_s2) clr_b_q <= 1'b0;
        else           clr_b_q <= clr_b;
    end

    //@mut-begin site=rst_consumer2 id=cons_b clk=clk_b sync_rst=rst_b_s2 raw_rst=rst_n foreign_rst=rst_a_s2 clr=clr_b_q q=q_b d=d_b
    always_ff @(posedge clk_b or negedge rst_b_s2) begin
        if (!rst_b_s2) q_b <= 1'b0;
        else           q_b <= d_b & ~clr_b_q;
    end
    //@mut-end
endmodule
